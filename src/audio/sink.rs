//! Shared 44.1 kHz stereo f32 dual-channel mixer and output sink (cpal or headless null).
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
/// Ring capacity (~1.5 seconds of 44.1 kHz stereo f32 per channel).
const MAX_RING_SAMPLES: usize = (SAMPLE_RATE as usize) * CHANNELS * 3 / 2;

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
            ring: VecDeque::with_capacity(MAX_RING_SAMPLES),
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
    volume: AtomicU32,
    paused: AtomicBool,
    stopped: AtomicBool,
    backend_name: &'static str,
    device_label: Mutex<String>,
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
                volume: AtomicU32::new(100),
                paused: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                backend_name: "null",
                device_label: Mutex::new("null".into()),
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
            volume: AtomicU32::new(100),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            backend_name: "cpal",
            device_label: Mutex::new(wanted.clone().unwrap_or_else(|| "default".into())),
            driver: Mutex::new(None),
        });
        let driver_mixer = Arc::clone(&mixer);
        let handle = std::thread::Builder::new()
            .name("rspc-audio-cpal".into())
            .spawn(move || cpal_driver(driver_mixer, wanted, ready_tx))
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
        *mixer.device_label.lock() = label.clone();
        *mixer.driver.lock() = Some(handle);
        log::info!("opened audio output ({label})");
        Ok(mixer)
    }

    #[cfg(test)]
    pub(super) fn new_manual() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MixerState::default()),
            space_avail: Condvar::new(),
            volume: AtomicU32::new(100),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            backend_name: "null",
            device_label: Mutex::new("null".into()),
            driver: Mutex::new(None),
        })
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
        let mut state = self.state.lock();
        state.next_generation = state.next_generation.wrapping_add(1).max(1);
        let generation = state.next_generation;
        state.main.generation = generation;
        state.main.ring.clear();
        state.main.fade_in_pos = 0;
        state.main.fade_in_total = 0;
        state.main.fade_in_started = false;
        state.fading = None;
        self.space_avail.notify_all();
        generation
    }

    /// Transition the current active stream to the fading channel and allocate
    /// a new generation for the incoming stream, crossfading over `seconds`.
    pub fn begin_crossfade(&self, seconds: u8) -> u64 {
        if seconds == 0 {
            return self.begin_hard_cut();
        }
        let mut state = self.state.lock();
        let total_frames = (seconds as usize) * (SAMPLE_RATE as usize);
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
            ring: VecDeque::with_capacity(MAX_RING_SAMPLES),
            fade_in_pos: 0,
            fade_in_total: if state.fading.is_some() {
                total_frames
            } else {
                0
            },
            fade_in_started: false,
        };
        self.space_avail.notify_all();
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
            let room = MAX_RING_SAMPLES.saturating_sub(ring.len());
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
        ((samples / CHANNELS) as u64) * 1000 / u64::from(SAMPLE_RATE)
    }

    fn gain(&self) -> f32 {
        let norm = (self.volume.load(Ordering::Relaxed).min(100) as f32) / 100.0;
        // Perceptual quadratic taper feels natural across 0..100%.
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
                    // Keep the outgoing track at full volume until incoming PCM arrives.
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
        if state.main.ring.len() < MAX_RING_SAMPLES / 2
            || state
                .fading
                .as_ref()
                .is_some_and(|f| f.ring.len() < MAX_RING_SAMPLES / 2)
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

/// Real-time headless drain loop for tests and `RSPC_AUDIO_BACKEND=null`.
fn null_driver(mixer: Arc<SharedMixer>) {
    // 20 ms at 44.1 kHz = 882 stereo frames.
    let mut scratch = vec![0.0_f32; 882 * CHANNELS];
    while !mixer.stopped.load(Ordering::Acquire) {
        mixer.pull_stereo_44100(&mut scratch);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Batch-pulling 4-point Catmull-Rom cubic resampler from 44.1 kHz to `dst_rate`.
/// Pulls from [`SharedMixer`] at most once per audio callback buffer.
pub(super) struct ResamplerState {
    src_rate: u32,
    dst_rate: u32,
    phase: f64,
    /// Four-frame sliding window `[h0, h1, h2, h3]` for cubic Hermite interpolation.
    hist: [[f32; 2]; 4],
    src_buf: Vec<f32>,
}

impl ResamplerState {
    pub(super) fn new(dst_rate: u32) -> Self {
        Self {
            src_rate: SAMPLE_RATE,
            dst_rate,
            phase: 1.0,
            hist: [[0.0; 2]; 4],
            src_buf: Vec::new(),
        }
    }

    pub(super) fn fill_stereo(
        &mut self,
        mixer: &SharedMixer,
        out_frames: usize,
        out: &mut Vec<f32>,
    ) {
        out.resize(out_frames * 2, 0.0);
        if out_frames == 0 {
            return;
        }
        if self.src_rate == self.dst_rate {
            mixer.pull_stereo_44100(out);
            return;
        }
        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);
        // Compute exact number of source frames needed for this whole output block.
        let mut sim_phase = self.phase;
        let mut needed = 0_usize;
        for _ in 0..out_frames {
            while sim_phase >= 1.0 {
                needed += 1;
                sim_phase -= 1.0;
            }
            sim_phase += step;
        }
        self.src_buf.resize(needed * 2, 0.0);
        if needed > 0 {
            mixer.pull_stereo_44100(&mut self.src_buf);
        }
        let mut cursor = 0_usize;
        for pair in out.as_chunks_mut::<2>().0 {
            while self.phase >= 1.0 {
                let next = [self.src_buf[cursor * 2], self.src_buf[cursor * 2 + 1]];
                cursor += 1;
                self.hist[0] = self.hist[1];
                self.hist[1] = self.hist[2];
                self.hist[2] = self.hist[3];
                self.hist[3] = next;
                self.phase -= 1.0;
            }
            let t = self.phase as f32;
            pair[0] = catmull_rom(
                self.hist[0][0],
                self.hist[1][0],
                self.hist[2][0],
                self.hist[3][0],
                t,
            )
            .clamp(-1.0, 1.0);
            pair[1] = catmull_rom(
                self.hist[0][1],
                self.hist[1][1],
                self.hist[2][1],
                self.hist[3][1],
                t,
            )
            .clamp(-1.0, 1.0);
            self.phase += step;
        }
    }
}

#[inline]
pub(super) fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * y1)
        + (-y0 + y2) * t
        + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
        + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
}

fn open_cpal_stream(
    mixer: &Arc<SharedMixer>,
    wanted_device: Option<&str>,
    broken: &Arc<AtomicBool>,
) -> Result<(cpal::Stream, String)> {
    let host = cpal::default_host();
    let device = if let Some(name) = wanted_device {
        host.output_devices()
            .context("listing audio output devices")?
            .find(|dev| dev.name().ok().as_deref() == Some(name))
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

    let broken_flag = Arc::clone(broken);
    let err_fn = move |err| {
        log::warn!("audio output stream error (reopening): {err}");
        broken_flag.store(true, Ordering::Release);
    };
    let m = Arc::clone(mixer);
    let mut resampler = ResamplerState::new(dst_rate);
    let mut scratch = Vec::with_capacity(4096);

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
        cpal::SampleFormat::F64 => device.build_output_stream(
            &config,
            move |data: &mut [f64], _| {
                let frames = data.len() / channels;
                resampler.fill_stereo(&m, frames, &mut scratch);
                write_channels(data, &scratch, channels, f64::from);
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
        cpal::SampleFormat::I32 => device.build_output_stream(
            &config,
            move |data: &mut [i32], _| {
                let frames = data.len() / channels;
                resampler.fill_stereo(&m, frames, &mut scratch);
                write_channels(data, &scratch, channels, |s| {
                    (f64::from(s.clamp(-1.0, 1.0)) * f64::from(i32::MAX)) as i32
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
}

fn cpal_driver(
    mixer: Arc<SharedMixer>,
    wanted_device: Option<String>,
    ready: std::sync::mpsc::Sender<Result<String>>,
) {
    let broken = Arc::new(AtomicBool::new(false));
    let mut active_stream = match open_cpal_stream(&mixer, wanted_device.as_deref(), &broken) {
        Ok((stream, label)) => {
            let _ = ready.send(Ok(label));
            Some(stream)
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };

    let mut retry_delay = Duration::from_millis(500);
    while !mixer.stopped.load(Ordering::Acquire) {
        if broken.swap(false, Ordering::AcqRel) || active_stream.is_none() {
            active_stream.take();
            std::thread::sleep(retry_delay);
            if mixer.stopped.load(Ordering::Acquire) {
                break;
            }
            match open_cpal_stream(&mixer, wanted_device.as_deref(), &broken) {
                Ok((stream, label)) => {
                    *mixer.device_label.lock() = label.clone();
                    log::info!("reopened audio output ({label})");
                    active_stream = Some(stream);
                    retry_delay = Duration::from_millis(500);
                }
                Err(error) => {
                    log::warn!("audio output reopen failed: {error:#}");
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(5));
                }
            }
            continue;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(active_stream);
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

/// Adapts `librespot-playback` PCM output directly into [`SharedMixer`] without
/// per-packet heap allocations.
pub struct SpotifySink {
    mixer: Arc<SharedMixer>,
    generation: Arc<AtomicU64>,
    scratch: Vec<f32>,
}

impl SpotifySink {
    pub fn new(mixer: Arc<SharedMixer>, generation: Arc<AtomicU64>) -> Self {
        Self {
            mixer,
            generation,
            scratch: Vec::with_capacity(4096),
        }
    }
}

impl Sink for SpotifySink {
    fn write(&mut self, packet: AudioPacket, _converter: &mut Converter) -> SinkResult<()> {
        let generation = self.generation.load(Ordering::Acquire);
        match packet {
            AudioPacket::Samples(samples) => {
                self.scratch.clear();
                self.scratch.extend(samples.iter().map(|&s| s as f32));
                let _ = self.mixer.push_f32(generation, &self.scratch);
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
