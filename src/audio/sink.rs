//! Shared 44.1 kHz stereo f32 mixer and output sink (cpal or headless null).
use anyhow::{Context, Result, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use librespot_playback::{
    audio_backend::{Sink, SinkError, SinkResult},
    convert::Converter,
    decoder::AudioPacket,
    mixer::VolumeGetter,
};
use parking_lot::{Condvar, Mutex};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

pub const SAMPLE_RATE: u32 = 44_100;
pub const CHANNELS: usize = 2;
/// Ring capacity (~1.5 seconds of 44.1 kHz stereo f32).
const MAX_RING_SAMPLES: usize = (SAMPLE_RATE as usize) * CHANNELS * 3 / 2;

struct MixerState {
    ring: VecDeque<f32>,
    fade_tail: VecDeque<f32>,
    fade_total_frames: usize,
    fade_pos_frames: usize,
    generation: u64,
}

impl Default for MixerState {
    fn default() -> Self {
        Self {
            ring: VecDeque::with_capacity(MAX_RING_SAMPLES),
            fade_tail: VecDeque::new(),
            fade_total_frames: 0,
            fade_pos_frames: 0,
            generation: 0,
        }
    }
}

pub struct SharedMixer {
    state: Mutex<MixerState>,
    space_avail: Condvar,
    volume: AtomicU32,
    paused: AtomicBool,
    stopped: AtomicBool,
    backend_name: &'static str,
    device_label: String,
    _driver: Option<std::thread::JoinHandle<()>>,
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
                volume: AtomicU32::new(100),
                paused: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                backend_name: "null",
                device_label: "null".into(),
                _driver: None,
            });
            let drain = Arc::clone(&mixer);
            std::thread::Builder::new()
                .name("rspc-audio-null".into())
                .spawn(move || null_driver(drain))
                .context("spawn null audio driver")?;
            return Ok(mixer);
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String>>();
        let wanted = device.map(str::to_owned);
        let mixer = Arc::new(Self {
            state: Mutex::new(MixerState::default()),
            space_avail: Condvar::new(),
            volume: AtomicU32::new(100),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            backend_name: "cpal",
            device_label: wanted.clone().unwrap_or_else(|| "default".into()),
            _driver: None,
        });
        let driver_mixer = Arc::clone(&mixer);
        std::thread::Builder::new()
            .name("rspc-audio-cpal".into())
            .spawn(move || cpal_driver(driver_mixer, wanted, ready_tx))
            .context("spawn cpal audio driver")?;
        let label = ready_rx
            .recv()
            .context("audio output thread exited during startup")??;
        log::info!("opened audio output ({label})");
        Ok(mixer)
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    pub fn device_label(&self) -> &str {
        &self.device_label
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

    pub fn generation(&self) -> u64 {
        self.state.lock().generation
    }

    /// Start a new track, optionally crossfading out whatever audio remains in
    /// the ring buffer. Returns the new generation token for the incoming decoder.
    pub fn begin_track(&self, crossfade_secs: u8) -> u64 {
        let mut state = self.state.lock();
        state.generation = state.generation.wrapping_add(1);
        if crossfade_secs > 0 && !state.ring.is_empty() {
            let mut tail = std::mem::take(&mut state.ring);
            let max_samples = (crossfade_secs as usize) * (SAMPLE_RATE as usize) * CHANNELS;
            tail.truncate(max_samples);
            let frames = tail.len() / CHANNELS;
            state.fade_tail = tail;
            state.fade_total_frames = frames;
            state.fade_pos_frames = 0;
        } else {
            state.ring.clear();
            state.fade_tail.clear();
            state.fade_total_frames = 0;
            state.fade_pos_frames = 0;
        }
        let generation = state.generation;
        self.space_avail.notify_all();
        generation
    }

    /// Flush all queued audio immediately and invalidate active decoders.
    pub fn clear(&self) -> u64 {
        let mut state = self.state.lock();
        state.generation = state.generation.wrapping_add(1);
        state.ring.clear();
        state.fade_tail.clear();
        state.fade_total_frames = 0;
        state.fade_pos_frames = 0;
        let generation = state.generation;
        self.space_avail.notify_all();
        generation
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        self.clear();
    }

    /// Push interleaved 44.1 kHz stereo `f32` samples with backpressure.
    /// Returns `false` when the generation has been superseded or shut down.
    pub fn push_f32(&self, generation: u64, samples: &[f32]) -> bool {
        let mut offset = 0;
        let mut state = self.state.lock();
        while offset < samples.len() {
            if self.stopped.load(Ordering::Acquire) || state.generation != generation {
                return false;
            }
            let room = MAX_RING_SAMPLES.saturating_sub(state.ring.len());
            if room == 0 {
                self.space_avail
                    .wait_for(&mut state, Duration::from_millis(50));
                continue;
            }
            let take = room.min(samples.len() - offset);
            state.ring.extend(&samples[offset..offset + take]);
            offset += take;
        }
        true
    }

    pub fn push_f64(&self, generation: u64, samples: &[f64]) -> bool {
        let converted: Vec<f32> = samples.iter().map(|&s| s as f32).collect();
        self.push_f32(generation, &converted)
    }

    /// Wait until all buffered samples for `generation` have played out.
    pub fn wait_drained(&self, generation: u64) -> bool {
        let mut state = self.state.lock();
        while !state.ring.is_empty() {
            if self.stopped.load(Ordering::Acquire) || state.generation != generation {
                return false;
            }
            self.space_avail
                .wait_for(&mut state, Duration::from_millis(25));
        }
        !self.stopped.load(Ordering::Acquire) && state.generation == generation
    }

    /// Milliseconds of audio currently buffered ahead of playback.
    pub fn buffered_ms(&self) -> u64 {
        let samples = self.state.lock().ring.len();
        ((samples / CHANNELS) as u64) * 1000 / u64::from(SAMPLE_RATE)
    }

    fn gain(&self) -> f32 {
        let norm = (self.volume.load(Ordering::Relaxed).min(100) as f32) / 100.0;
        // Perceptual quadratic taper feels natural across 0..100%.
        norm * norm
    }

    /// Pull `frames` stereo frames (at 44.1 kHz) into `out` (length `frames * 2`).
    fn pull_stereo_44100(&self, out: &mut [f32]) {
        if self.paused.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            out.fill(0.0);
            return;
        }
        let gain = self.gain();
        let mut state = self.state.lock();
        for pair in out.as_chunks_mut::<2>().0 {
            let (mut l, mut r) = match (state.ring.pop_front(), state.ring.pop_front()) {
                (Some(l), Some(r)) => (l, r),
                _ => (0.0, 0.0),
            };
            if let (Some(tl), Some(tr)) = (state.fade_tail.pop_front(), state.fade_tail.pop_front())
            {
                let total = state.fade_total_frames.max(1) as f32;
                let alpha = (state.fade_pos_frames as f32 / total).clamp(0.0, 1.0);
                state.fade_pos_frames = state.fade_pos_frames.saturating_add(1);
                l = l * alpha + tl * (1.0 - alpha);
                r = r * alpha + tr * (1.0 - alpha);
            }
            pair[0] = (l * gain).clamp(-1.0, 1.0);
            pair[1] = (r * gain).clamp(-1.0, 1.0);
        }
        if state.ring.len() < MAX_RING_SAMPLES / 2 {
            self.space_avail.notify_all();
        }
    }
}

/// Real-time headless drain loop for tests and `RSPC_AUDIO_BACKEND=null`.
fn null_driver(mixer: Arc<SharedMixer>) {
    // 20 ms at 44.1 kHz = 882 stereo frames.
    let mut scratch = vec![0.0_f32; 882 * CHANNELS];
    while !mixer.stopped.load(Ordering::Acquire) {
        mixer.pull_stereo_44100(&mut scratch);
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct ResamplerState {
    src_rate: u32,
    dst_rate: u32,
    phase: f64,
    prev: [f32; 2],
    curr: [f32; 2],
}

impl ResamplerState {
    fn new(dst_rate: u32) -> Self {
        Self {
            src_rate: SAMPLE_RATE,
            dst_rate,
            phase: 1.0,
            prev: [0.0, 0.0],
            curr: [0.0, 0.0],
        }
    }

    fn fill_stereo(&mut self, mixer: &SharedMixer, out_frames: usize, scratch: &mut Vec<f32>) {
        scratch.resize(out_frames * 2, 0.0);
        if self.src_rate == self.dst_rate {
            mixer.pull_stereo_44100(scratch);
            return;
        }
        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);
        let mut one = [0.0_f32; 2];
        for pair in scratch.as_chunks_mut::<2>().0 {
            while self.phase >= 1.0 {
                self.prev = self.curr;
                mixer.pull_stereo_44100(&mut one);
                self.curr = one;
                self.phase -= 1.0;
            }
            let t = self.phase as f32;
            pair[0] = self.prev[0] + (self.curr[0] - self.prev[0]) * t;
            pair[1] = self.prev[1] + (self.curr[1] - self.prev[1]) * t;
            self.phase += step;
        }
    }
}

fn cpal_driver(
    mixer: Arc<SharedMixer>,
    wanted_device: Option<String>,
    ready: std::sync::mpsc::Sender<Result<String>>,
) {
    let setup = (|| -> Result<(cpal::Stream, String)> {
        let host = cpal::default_host();
        let device = if let Some(name) = wanted_device {
            host.output_devices()
                .context("listing audio output devices")?
                .find(|dev| dev.name().ok().as_deref() == Some(name.as_str()))
                .with_context(|| format!("audio output device {name:?} not found"))?
        } else {
            host.default_output_device()
                .context("no default audio output device available")?
        };
        let label = device.name().unwrap_or_else(|_| "default".into());
        let supported = device
            .default_output_config()
            .context("reading default audio output configuration")?;
        let channels = supported.channels() as usize;
        ensure!(channels >= 1, "audio device has zero channels");
        let dst_rate = supported.sample_rate().0;
        let sample_format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();

        let err_fn = |err| log::warn!("audio output stream error: {err}");
        let m = Arc::clone(&mixer);
        let mut resampler = ResamplerState::new(dst_rate);
        let mut scratch = Vec::new();

        let stream = match sample_format {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    let frames = data.len() / channels;
                    resampler.fill_stereo(&m, frames, &mut scratch);
                    write_channels(data, &scratch, channels, |s| s);
                },
                err_fn,
                None,
            )?,
            cpal::SampleFormat::I16 => device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let frames = data.len() / channels;
                    resampler.fill_stereo(&m, frames, &mut scratch);
                    write_channels(data, &scratch, channels, |s| {
                        (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
                    });
                },
                err_fn,
                None,
            )?,
            cpal::SampleFormat::U16 => device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    let frames = data.len() / channels;
                    resampler.fill_stereo(&m, frames, &mut scratch);
                    write_channels(data, &scratch, channels, |s| {
                        ((s.clamp(-1.0, 1.0) * 0.5 + 0.5) * f32::from(u16::MAX)) as u16
                    });
                },
                err_fn,
                None,
            )?,
            other => anyhow::bail!("unsupported audio output sample format: {other:?}"),
        };
        stream.play().context("starting audio output stream")?;
        Ok((stream, label))
    })();

    match setup {
        Ok((_stream, label)) => {
            let _ = ready.send(Ok(label));
            while !mixer.stopped.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Err(error) => {
            let _ = ready.send(Err(error));
        }
    }
}

fn write_channels<T: Copy>(
    out: &mut [T],
    stereo: &[f32],
    channels: usize,
    convert: impl Fn(f32) -> T,
) {
    for (frame, pair) in out
        .chunks_exact_mut(channels)
        .zip(stereo.as_chunks::<2>().0)
    {
        if channels == 1 {
            frame[0] = convert(0.5 * (pair[0] + pair[1]));
        } else {
            frame[0] = convert(pair[0]);
            frame[1] = convert(pair[1]);
            for extra in &mut frame[2..] {
                *extra = convert(0.0);
            }
        }
    }
}

/// Adapts `librespot-playback` PCM output directly into [`SharedMixer`].
pub struct SpotifySink {
    mixer: Arc<SharedMixer>,
    generation: Arc<AtomicU64>,
}

impl SpotifySink {
    pub fn new(mixer: Arc<SharedMixer>, generation: Arc<AtomicU64>) -> Self {
        Self { mixer, generation }
    }
}

impl Sink for SpotifySink {
    fn write(&mut self, packet: AudioPacket, _converter: &mut Converter) -> SinkResult<()> {
        let generation = self.generation.load(Ordering::Acquire);
        match packet {
            AudioPacket::Samples(samples) => {
                let _ = self.mixer.push_f64(generation, &samples);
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
