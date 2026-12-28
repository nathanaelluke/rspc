//! Unified in-process audio engine for Spotify, local files, and HTTP streams.
mod local;
pub mod sink;
mod spotify;

use crate::{
    config::PlayerSettings,
    fields::Fields,
    model::TrackInfo,
    playback::{AudioUpdate, Backend},
};
use anyhow::Result;
use librespot_core::session::Session;
use local::LocalPlayback;
use sink::SharedMixer;
use spotify::SpotifyPlayback;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::sync::mpsc;

pub fn probe_local_track(path: &Path) -> Option<TrackInfo> {
    local::probe_metadata(path)
}

pub fn read_local_artwork(path: &Path) -> Option<(String, Vec<u8>)> {
    local::read_embedded_artwork(path)
}

pub struct AudioEngine {
    mixer: Arc<SharedMixer>,
    local: LocalPlayback,
    spotify: parking_lot::Mutex<Option<SpotifyPlayback>>,
    fading_spotify: parking_lot::Mutex<Option<SpotifyPlayback>>,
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
            fading_spotify: parking_lot::Mutex::new(None),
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

    fn stop_fading_spotify(&self) {
        if let Some(old) = self.fading_spotify.lock().take() {
            old.shutdown();
        }
    }

    /// Tear down cached Spotify playback handles (e.g. after `rspc login --logout`).
    pub fn reset_spotify(&self) {
        self.stop_fading_spotify();
        if let Some(old) = self.spotify.lock().take() {
            old.shutdown();
        }
        if *self.active_backend.lock() == Some(Backend::Spotify) {
            self.mixer.clear();
            *self.active_backend.lock() = None;
        }
    }

    pub fn play_local(
        &self,
        uri: &str,
        request: u64,
        position_ms: u64,
        music_dir: Option<PathBuf>,
        crossfade_secs: Option<u8>,
    ) -> Result<()> {
        let fade = crossfade_secs.unwrap_or(0);
        self.stop_fading_spotify();
        let generation = if fade > 0 {
            if let Some(sp) = self.spotify.lock().take() {
                sp.detach_for_fade();
                *self.fading_spotify.lock() = Some(sp);
            }
            self.mixer.begin_crossfade(fade)
        } else {
            if let Some(sp) = self.spotify.lock().as_ref() {
                sp.stop();
            }
            self.mixer.begin_hard_cut()
        };
        self.mixer.set_paused(false);
        *self.active_backend.lock() = Some(Backend::Mpd);
        self.local
            .load(uri, request, generation, position_ms, music_dir, fade > 0)
    }

    pub fn play_spotify(
        &self,
        session: Session,
        settings: &PlayerSettings,
        uri: &str,
        request: u64,
        position_ms: u64,
        crossfade_secs: Option<u8>,
    ) -> Result<()> {
        let fade = crossfade_secs.unwrap_or(0);
        self.stop_fading_spotify();
        let generation = if fade > 0 {
            self.local.handoff_to_fading();
            if let Some(sp) = self.spotify.lock().take() {
                sp.detach_for_fade();
                *self.fading_spotify.lock() = Some(sp);
            }
            self.mixer.begin_crossfade(fade)
        } else {
            self.local.stop();
            self.mixer.begin_hard_cut()
        };
        self.mixer.set_paused(false);
        *self.active_backend.lock() = Some(Backend::Spotify);
        let mut guard = self.spotify.lock();
        if guard.as_ref().is_none_or(|sp| {
            sp.is_invalid()
                || !sp.same_session(&session)
                || sp.normalization() != settings.normalization
        }) {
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
        self.stop_fading_spotify();
        if let Some(sp) = self.spotify.lock().as_ref() {
            sp.stop();
        }
        self.mixer.clear();
        self.mixer.set_paused(false);
        *self.active_backend.lock() = None;
    }

    pub fn seek(&self, position_ms: u64) -> Result<()> {
        self.stop_fading_spotify();
        match *self.active_backend.lock() {
            Some(Backend::Mpd) => self.local.seek(position_ms),
            Some(Backend::Spotify) => {
                if let Some(sp) = self.spotify.lock().as_ref() {
                    let generation = self.mixer.clear();
                    sp.seek(generation, position_ms);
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
        self.stop_fading_spotify();
        if let Some(sp) = self.spotify.lock().take() {
            sp.shutdown();
        }
        self.mixer.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::sink::{ResamplerState, SAMPLE_RATE, SpotifySink};
    use librespot_playback::{audio_backend::Sink, convert::Converter, decoder::AudioPacket};
    use std::sync::atomic::AtomicU64;

    fn write_test_wav(path: &std::path::Path, frames: usize, freq: f32) {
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

    #[tokio::test]
    async fn local_wav_decodes_and_ends_cleanly_on_null_sink() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        write_test_wav(&wav, 4410, 440.0);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio.set_volume(75);
        assert_eq!(audio.volume(), 75);
        audio
            .play_local(&format!("mpd:{}", wav.display()), 1, 0, None, None)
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

    #[tokio::test]
    async fn seeking_a_paused_local_track_applies_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("long.wav");
        write_test_wav(&wav, SAMPLE_RATE as usize * 4, 440.0);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio
            .play_local(&format!("mpd:{}", wav.display()), 1, 0, None, None)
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
        audio.pause();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        audio.seek(2000).unwrap();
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
        audio.shutdown();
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
    fn input_catmull_rom_resampler_handles_96khz_cleanly() {
        let mut phase = 0.0;
        let mut hist = [[0.0; 2]; 4];
        let mut primed = false;
        let mut out = Vec::new();
        let input = vec![0.4_f32; 4096];
        local::resample_to_stereo_44100(
            &input,
            2,
            96_000,
            &mut phase,
            &mut hist,
            &mut primed,
            &mut out,
        );
        assert!(!out.is_empty());
        for &s in &out[10..] {
            assert!((s - 0.4).abs() < 0.01, "expected ~0.4, got {s}");
        }
    }
}
