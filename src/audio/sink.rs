//! Shared native-rate stereo f32 dual-channel mixer and Spotify sink adapter.
mod output;

use super::resample::SincResampler;
use anyhow::{Context, Result};
use librespot_playback::{
    audio_backend::{Sink, SinkError, SinkResult},
    convert::Converter,
    decoder::AudioPacket,
    mixer::VolumeGetter,
};
use output::{cpal_driver, null_driver};
use parking_lot::{Condvar, Mutex};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

#[cfg(test)]
pub(in crate::audio) use output::ResamplerState;
pub use output::{OutputDevice, enumerate_outputs};

pub const SAMPLE_RATE: u32 = 44_100;
pub const CHANNELS: usize = 2;

fn ring_capacity(rate: u32) -> usize {
    (rate.max(8_000) as usize) * CHANNELS * 3 / 2
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    Interrupted,
    Superseded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainOutcome {
    Drained,
    Interrupted,
    Superseded,
}

struct MainChannel {
    generation: u64,
    ring: VecDeque<f32>,
    fade_in_pos: usize,
    fade_in_total: usize,
    /// Stays false until the incoming track delivers its first PCM frame, so
    /// network buffering never wastes the fade-in ramp against silence.
    fade_in_started: bool,
}

impl Default for MainChannel {
    fn default() -> Self {
        Self {
            generation: 0,
            ring: VecDeque::with_capacity(ring_capacity(SAMPLE_RATE)),
            fade_in_pos: 0,
            fade_in_total: 0,
            fade_in_started: false,
        }
    }
}

struct FadeChannel {
    generation: u64,
    ring: VecDeque<f32>,
    pos_frames: usize,
    total_frames: usize,
}

#[derive(Default)]
struct MixerState {
    next_generation: u64,
    main: MainChannel,
    fading: Option<FadeChannel>,
}

pub struct SharedMixer {
    state: Mutex<MixerState>,
    space_avail: Condvar,
    sample_rate: AtomicU32,
    volume: AtomicU32,
    paused: AtomicBool,
    stopped: AtomicBool,
    backend_name: &'static str,
    device_label: Mutex<String>,
    wanted_device: Mutex<Option<String>>,
    reopen_requested: AtomicBool,
    driver: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl SharedMixer {
    pub fn open(device: Option<&str>, force_null: bool) -> Result<Arc<Self>> {
        let use_null = force_null
            || std::env::var("RSPC_AUDIO_BACKEND")
                .is_ok_and(|v| v.eq_ignore_ascii_case("null") || v.eq_ignore_ascii_case("none"));
        if use_null {
            let mixer = Arc::new(Self {
                state: Mutex::new(MixerState::default()),
                space_avail: Condvar::new(),
                sample_rate: AtomicU32::new(SAMPLE_RATE),
                volume: AtomicU32::new(100),
                paused: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                backend_name: "null",
                device_label: Mutex::new("null".into()),
                wanted_device: Mutex::new(None),
                reopen_requested: AtomicBool::new(false),
                driver: Mutex::new(None),
            });
            let drain = Arc::clone(&mixer);
            let handle = std::thread::Builder::new()
                .name("rspc-audio-null".into())
                .spawn(move || null_driver(drain))
                .context("spawn null audio driver")?;
            *mixer.driver.lock() = Some(handle);
            return Ok(mixer);
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String>>();
        let wanted = device.map(str::to_owned);
        let mixer = Arc::new(Self {
            state: Mutex::new(MixerState::default()),
            space_avail: Condvar::new(),
            sample_rate: AtomicU32::new(SAMPLE_RATE),
            volume: AtomicU32::new(100),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            backend_name: "cpal",
            device_label: Mutex::new(wanted.clone().unwrap_or_else(|| "default".into())),
            wanted_device: Mutex::new(wanted),
            reopen_requested: AtomicBool::new(false),
            driver: Mutex::new(None),
        });
        let driver_mixer = Arc::clone(&mixer);
        let handle = std::thread::Builder::new()
            .name("rspc-audio-cpal".into())
            .spawn(move || cpal_driver(driver_mixer, ready_tx))
            .context("spawn cpal audio driver")?;
        let label = match ready_rx
            .recv()
            .context("audio output thread exited during startup")
            .and_then(|r| r)
        {
            Ok(label) => label,
            Err(error) => {
                mixer.stopped.store(true, Ordering::Release);
                let _ = handle.join();
                return Err(error);
            }
        };
        mixer.set_device_label(label.clone());
        *mixer.driver.lock() = Some(handle);
        log::info!("opened audio output ({label}, {} Hz)", mixer.sample_rate());
        Ok(mixer)
    }

    #[cfg(test)]
    pub(super) fn new_manual() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MixerState::default()),
            space_avail: Condvar::new(),
            sample_rate: AtomicU32::new(SAMPLE_RATE),
            volume: AtomicU32::new(100),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            backend_name: "null",
            device_label: Mutex::new("null".into()),
            wanted_device: Mutex::new(None),
            reopen_requested: AtomicBool::new(false),
            driver: Mutex::new(None),
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Acquire).max(8_000)
    }

    pub(super) fn set_sample_rate(&self, rate: u32) {
        let rate = rate.max(8_000);
        let prev = self.sample_rate.swap(rate, Ordering::AcqRel);
        if prev != rate {
            let mut state = self.state.lock();
            state.main.ring.clear();
            state.fading = None;
            drop(state);
            self.space_avail.notify_all();
        }
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(super) fn wanted_device(&self) -> Option<String> {
        self.wanted_device.lock().clone()
    }

    pub(super) fn take_reopen(&self) -> bool {
        self.reopen_requested.swap(false, Ordering::AcqRel)
    }

    /// Switch the CPAL output device at runtime (reopens stream on driver thread).
    pub fn set_output_device(&self, device: Option<String>) {
        let mut current = self.wanted_device.lock();
        if *current != device {
            *current = device;
            drop(current);
            self.reopen_requested.store(true, Ordering::Release);
        }
    }

    pub(super) fn set_device_label(&self, label: String) {
        *self.device_label.lock() = label;
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    pub fn device_label(&self) -> String {
        self.device_label.lock().clone()
    }

    #[cfg(test)]
    pub fn volume(&self) -> u8 {
        self.volume.load(Ordering::Relaxed).min(100) as u8
    }

    pub fn set_volume(&self, value: u8) {
        self.volume
            .store(u32::from(value.min(100)), Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        self.space_avail.notify_all();
    }

    pub fn wake_writers(&self) {
        self.space_avail.notify_all();
    }

    pub fn generation(&self) -> u64 {
        self.state.lock().main.generation
    }

    /// Start a new track immediately, discarding any previous audio or fade tail.
    pub fn begin_hard_cut(&self) -> u64 {
        self.hard_cut(&mut self.state.lock())
    }

    /// Commit a seek only if its decoder still owns the main channel.
    pub fn clear_if_current(&self, expected_generation: u64) -> Option<u64> {
        let mut state = self.state.lock();
        (state.main.generation == expected_generation).then(|| self.hard_cut(&mut state))
    }

    /// Release a retiring writer without disturbing a newer main channel.
    pub(super) fn retire(&self, generation: u64) {
        let mut state = self.state.lock();
        if state.main.generation == generation {
            self.hard_cut(&mut state);
        } else if state
            .fading
            .as_ref()
            .is_some_and(|fade| fade.generation == generation)
        {
            state.fading = None;
            state.main.fade_in_total = 0;
            self.wake_writers();
        }
    }

    fn hard_cut(&self, state: &mut MixerState) -> u64 {
        state.next_generation = state.next_generation.wrapping_add(1).max(1);
        let generation = state.next_generation;
        state.main.generation = generation;
        state.main.ring.clear();
        state.main.fade_in_pos = 0;
        state.main.fade_in_total = 0;
        state.main.fade_in_started = false;
        state.fading = None;
        self.wake_writers();
        generation
    }

    /// Transition the current active stream to the fading channel and allocate
    /// a new generation for the incoming stream, crossfading over `seconds`.
    pub fn begin_crossfade(&self, seconds: u8) -> u64 {
        if seconds == 0 {
            return self.begin_hard_cut();
        }
        let rate = self.sample_rate();
        let cap = ring_capacity(rate);
        let mut state = self.state.lock();
        let total_frames = (seconds as usize) * (rate as usize);
        let old_gen = state.main.generation;
        let old_ring = std::mem::take(&mut state.main.ring);
        state.fading = if old_gen != 0 {
            Some(FadeChannel {
                generation: old_gen,
                ring: old_ring,
                pos_frames: 0,
                total_frames,
            })
        } else {
            None
        };
        state.next_generation = state.next_generation.wrapping_add(1).max(1);
        let generation = state.next_generation;
        state.main = MainChannel {
            generation,
            ring: VecDeque::with_capacity(cap),
            fade_in_pos: 0,
            fade_in_total: if state.fading.is_some() {
                total_frames
            } else {
                0
            },
            fade_in_started: false,
        };
        self.wake_writers();
        generation
    }

    /// Flush all queued audio immediately and invalidate active decoders.
    pub fn clear(&self) -> u64 {
        self.begin_hard_cut()
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        self.clear();
        if let Some(handle) = self.driver.lock().take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }

    /// Push interleaved 44.1 kHz stereo `f32` samples for `generation` (either
    /// the active main channel or an active fading-out channel) with backpressure.
    pub fn push_f32_until(
        &self,
        generation: u64,
        samples: &[f32],
        interrupt: impl Fn() -> bool,
    ) -> PushOutcome {
        let mut offset = 0;
        let mut state = self.state.lock();
        while offset < samples.len() {
            if self.stopped.load(Ordering::Acquire) {
                return PushOutcome::Superseded;
            }
            if interrupt() {
                return PushOutcome::Interrupted;
            }
            let ring = if state.main.generation == generation {
                &mut state.main.ring
            } else if let Some(fading) =
                state.fading.as_mut().filter(|f| f.generation == generation)
            {
                &mut fading.ring
            } else {
                return PushOutcome::Superseded;
            };
            let cap = ring_capacity(self.sample_rate());
            let room = cap.saturating_sub(ring.len());
            if room == 0 {
                self.space_avail
                    .wait_for(&mut state, Duration::from_millis(25));
                continue;
            }
            let take = room.min(samples.len() - offset);
            ring.extend(&samples[offset..offset + take]);
            offset += take;
        }
        PushOutcome::Pushed
    }

    pub fn push_f32(&self, generation: u64, samples: &[f32]) -> bool {
        self.push_f32_until(generation, samples, || false) == PushOutcome::Pushed
    }

    /// Wait until all buffered samples on the main channel for `generation`
    /// have played out. Returns `Superseded` if a crossfade, skip, seek, or
    /// stop took over.
    pub fn wait_drained_until(
        &self,
        generation: u64,
        interrupt: impl Fn() -> bool,
    ) -> DrainOutcome {
        let mut state = self.state.lock();
        loop {
            if self.stopped.load(Ordering::Acquire) || state.main.generation != generation {
                return DrainOutcome::Superseded;
            }
            if interrupt() {
                return DrainOutcome::Interrupted;
            }
            if state.main.ring.is_empty() {
                return DrainOutcome::Drained;
            }
            self.space_avail
                .wait_for(&mut state, Duration::from_millis(25));
        }
    }

    /// Milliseconds of audio currently buffered ahead of playback on the main channel.
    pub fn buffered_ms(&self) -> u64 {
        let samples = self.state.lock().main.ring.len();
        ((samples / CHANNELS) as u64) * 1000 / u64::from(self.sample_rate())
    }

    fn gain(&self) -> f32 {
        let norm = (self.volume.load(Ordering::Relaxed).min(100) as f32) / 100.0;
        norm * norm
    }

    /// Pull a full batch of stereo 44.1 kHz frames into `out` under a single lock.
    pub(super) fn pull_stereo_44100(&self, out: &mut [f32]) {
        if self.paused.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            out.fill(0.0);
            return;
        }
        let gain = self.gain();
        let mut state = self.state.lock();
        let mut should_notify = false;
        for pair in out.as_chunks_mut::<2>().0 {
            let (mut l, mut r) = match (state.main.ring.pop_front(), state.main.ring.pop_front()) {
                (Some(l), Some(r)) => {
                    if state.main.fade_in_total > 0 {
                        state.main.fade_in_started = true;
                    }
                    (l, r)
                }
                _ => (0.0, 0.0),
            };
            let waiting_for_incoming = state.main.fade_in_total > 0 && !state.main.fade_in_started;
            if state.main.fade_in_total > 0 && state.main.fade_in_started {
                let alpha =
                    (state.main.fade_in_pos as f32 / state.main.fade_in_total as f32).min(1.0);
                let in_gain = (alpha * std::f32::consts::FRAC_PI_2).sin();
                l *= in_gain;
                r *= in_gain;
                state.main.fade_in_pos = state.main.fade_in_pos.saturating_add(1);
                if state.main.fade_in_pos >= state.main.fade_in_total {
                    state.main.fade_in_total = 0;
                    state.main.fade_in_pos = 0;
                    state.main.fade_in_started = false;
                }
            }
            let mut fade_done = false;
            if let Some(fading) = state.fading.as_mut() {
                let (fl, fr) = match (fading.ring.pop_front(), fading.ring.pop_front()) {
                    (Some(fl), Some(fr)) => (fl, fr),
                    _ => (0.0, 0.0),
                };
                if waiting_for_incoming {
                    l += fl;
                    r += fr;
                } else {
                    let alpha =
                        (fading.pos_frames as f32 / fading.total_frames.max(1) as f32).min(1.0);
                    let out_gain = (alpha * std::f32::consts::FRAC_PI_2).cos();
                    l += fl * out_gain;
                    r += fr * out_gain;
                    fading.pos_frames = fading.pos_frames.saturating_add(1);
                    if fading.pos_frames >= fading.total_frames {
                        fade_done = true;
                    }
                }
            }
            if fade_done {
                state.fading = None;
                should_notify = true;
            }
            pair[0] = (l * gain).clamp(-1.0, 1.0);
            pair[1] = (r * gain).clamp(-1.0, 1.0);
        }
        let half_cap = ring_capacity(self.sample_rate()) / 2;
        if state.main.ring.len() < half_cap
            || state
                .fading
                .as_ref()
                .is_some_and(|f| f.ring.len() < half_cap)
        {
            should_notify = true;
        }
        drop(state);
        if should_notify {
            self.space_avail.notify_all();
        }
    }
}

impl Drop for SharedMixer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Adapts `librespot-playback` 44.1 kHz PCM output into [`SharedMixer`] at the
/// mixer's native sample rate using single-pass windowed-sinc resampling.
pub struct SpotifySink {
    mixer: Arc<SharedMixer>,
    generation: Arc<AtomicU64>,
    resampler: SincResampler,
    raw: Vec<f32>,
    resampled: Vec<f32>,
}

impl SpotifySink {
    pub fn new(mixer: Arc<SharedMixer>, generation: Arc<AtomicU64>) -> Self {
        Self {
            mixer,
            generation,
            resampler: SincResampler::new(),
            raw: Vec::with_capacity(4096),
            resampled: Vec::with_capacity(4096),
        }
    }
}

impl Sink for SpotifySink {
    fn write(&mut self, packet: AudioPacket, _converter: &mut Converter) -> SinkResult<()> {
        let generation = self.generation.load(Ordering::Acquire);
        match packet {
            AudioPacket::Samples(samples) => {
                self.raw.clear();
                self.raw.extend(samples.iter().map(|&s| s as f32));
                let dst_rate = self.mixer.sample_rate();
                if dst_rate == SAMPLE_RATE {
                    let _ = self.mixer.push_f32(generation, &self.raw);
                } else {
                    self.resampled.clear();
                    self.resampler.process_interleaved(
                        &self.raw,
                        CHANNELS,
                        SAMPLE_RATE,
                        dst_rate,
                        1.0,
                        &mut self.resampled,
                    );
                    let _ = self.mixer.push_f32(generation, &self.resampled);
                }
                Ok(())
            }
            AudioPacket::Raw(_) => Err(SinkError::InvalidParams(
                "passthrough packets are not supported".into(),
            )),
        }
    }
}

/// Unity volume getter for `librespot-playback` because [`SharedMixer`] applies
/// unified volume across both Spotify and local sources.
pub struct UnityVolume;

impl VolumeGetter for UnityVolume {
    fn attenuation_factor(&self) -> f64 {
        1.0
    }
}
