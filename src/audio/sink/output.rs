//! Audio output drivers (`cpal` with auto-recovery, headless `null`) and
//! batch-pulling 4-point Catmull-Rom cubic resampler.
use super::{CHANNELS, SAMPLE_RATE, SharedMixer};
use anyhow::{Context, Result, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Real-time headless drain loop for tests and `RSPC_AUDIO_BACKEND=null`.
pub(super) fn null_driver(mixer: Arc<SharedMixer>) {
    // 20 ms at 44.1 kHz = 882 stereo frames.
    let mut scratch = vec![0.0_f32; 882 * CHANNELS];
    while !mixer.is_stopped() {
        mixer.pull_stereo_44100(&mut scratch);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Batch-pulling 4-point Catmull-Rom cubic resampler from 44.1 kHz to `dst_rate`.
/// Pulls from [`SharedMixer`] at most once per audio callback buffer.
pub(in crate::audio) struct ResamplerState {
    src_rate: u32,
    dst_rate: u32,
    phase: f64,
    /// Four-frame sliding window `[h0, h1, h2, h3]` for cubic Hermite interpolation.
    hist: [[f32; 2]; 4],
    src_buf: Vec<f32>,
}

impl ResamplerState {
    pub(in crate::audio) fn new(dst_rate: u32) -> Self {
        Self {
            src_rate: SAMPLE_RATE,
            dst_rate,
            phase: 1.0,
            hist: [[0.0; 2]; 4],
            src_buf: Vec::new(),
        }
    }

    pub(in crate::audio) fn fill_stereo(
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
pub(in crate::audio) fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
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

pub(super) fn cpal_driver(mixer: Arc<SharedMixer>, ready: std::sync::mpsc::Sender<Result<String>>) {
    let broken = Arc::new(AtomicBool::new(false));
    let initial_device = mixer.wanted_device();
    let mut active_stream = match open_cpal_stream(&mixer, initial_device.as_deref(), &broken) {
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
    while !mixer.is_stopped() {
        let switched = mixer.take_reopen();
        if switched || broken.swap(false, Ordering::AcqRel) || active_stream.is_none() {
            active_stream.take();
            if !switched {
                std::thread::sleep(retry_delay);
                if mixer.is_stopped() {
                    break;
                }
            }
            let target = mixer.wanted_device();
            match open_cpal_stream(&mixer, target.as_deref(), &broken) {
                Ok((stream, label)) => {
                    mixer.set_device_label(label.clone());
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
