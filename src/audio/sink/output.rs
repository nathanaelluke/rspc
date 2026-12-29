//! Audio output drivers (`cpal` with native sample rate & auto-recovery, headless `null`)
//! and output device enumeration.
use super::{CHANNELS, SharedMixer};
use anyhow::{Context, Result, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Descriptor for an available audio output exposed via MPD's `outputs` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputDevice {
    pub id: u32,
    pub name: String,
    pub enabled: bool,
    pub plugin: &'static str,
}

/// Enumerate audio output devices for `outputs` / `enableoutput` / `toggleoutput`.
/// In null/test mode, exposes a single virtual output without probing host audio.
pub fn enumerate_outputs(active_device: Option<&str>, force_null: bool) -> Vec<OutputDevice> {
    let use_null = force_null
        || cfg!(test)
        || std::env::var("RSPC_AUDIO_BACKEND")
            .is_ok_and(|v| v.eq_ignore_ascii_case("null") || v.eq_ignore_ascii_case("none"));
    if use_null {
        return vec![OutputDevice {
            id: 0,
            name: "rspc audio".into(),
            enabled: true,
            plugin: "in-process",
        }];
    }
    let mut names = Vec::new();
    if let Ok(devices) = cpal::default_host().output_devices() {
        for dev in devices {
            if let Ok(name) = dev.name()
                && !name.is_empty()
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    names.sort();
    let mut out = Vec::with_capacity(names.len() + 1);
    let matched_named = active_device.is_some_and(|want| names.iter().any(|n| n == want));
    out.push(OutputDevice {
        id: 0,
        name: "System Default".into(),
        enabled: !matched_named,
        plugin: "cpal",
    });
    for (idx, name) in names.into_iter().enumerate() {
        let enabled = active_device.is_some_and(|want| want == name);
        out.push(OutputDevice {
            id: (idx + 1) as u32,
            name,
            enabled,
            plugin: "cpal",
        });
    }
    out
}

/// Real-time headless drain loop for tests and `RSPC_AUDIO_BACKEND=null`.
pub(super) fn null_driver(mixer: Arc<SharedMixer>) {
    // 20 ms chunks at the mixer's current sample rate.
    let mut scratch = Vec::new();
    while !mixer.is_stopped() {
        let frames = (mixer.sample_rate() as usize) / 50;
        scratch.resize(frames * CHANNELS, 0.0);
        mixer.pull_stereo_44100(&mut scratch);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Test-only adapter matching the legacy output resampler signature, backed by
/// [`crate::audio::resample::SincResampler`].
#[cfg(test)]
pub(in crate::audio) struct ResamplerState {
    dst_rate: u32,
    sinc: crate::audio::resample::SincResampler,
    src_buf: Vec<f32>,
}

#[cfg(test)]
impl ResamplerState {
    pub(in crate::audio) fn new(dst_rate: u32) -> Self {
        Self {
            dst_rate,
            sinc: crate::audio::resample::SincResampler::new(),
            src_buf: Vec::new(),
        }
    }

    pub(in crate::audio) fn fill_stereo(
        &mut self,
        mixer: &SharedMixer,
        out_frames: usize,
        out: &mut Vec<f32>,
    ) {
        out.clear();
        if out_frames == 0 {
            return;
        }
        let src_rate = mixer.sample_rate();
        if src_rate == self.dst_rate {
            out.resize(out_frames * 2, 0.0);
            mixer.pull_stereo_44100(out);
            return;
        }
        let needed = ((out_frames as f64) * f64::from(src_rate) / f64::from(self.dst_rate)).ceil()
            as usize
            + 32;
        self.src_buf.resize(needed * 2, 0.0);
        mixer.pull_stereo_44100(&mut self.src_buf);
        self.sinc
            .process_interleaved(&self.src_buf, CHANNELS, src_rate, self.dst_rate, 1.0, out);
        out.resize(out_frames * 2, 0.0);
    }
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
    // Run the shared mixer directly at the hardware device's native sample rate
    // so sources are resampled at most once (with zero resampling on the RT callback).
    mixer.set_sample_rate(dst_rate);

    let broken_flag = Arc::clone(broken);
    let err_fn = move |err| {
        log::warn!("audio output stream error (reopening): {err}");
        broken_flag.store(true, Ordering::Release);
    };
    let m = Arc::clone(mixer);
    let mut scratch = Vec::with_capacity(4096);

    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                let frames = data.len() / channels;
                scratch.resize(frames * CHANNELS, 0.0);
                m.pull_stereo_44100(&mut scratch);
                write_channels(data, &scratch, channels, |s| s);
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::F64 => device.build_output_stream(
            &config,
            move |data: &mut [f64], _| {
                let frames = data.len() / channels;
                scratch.resize(frames * CHANNELS, 0.0);
                m.pull_stereo_44100(&mut scratch);
                write_channels(data, &scratch, channels, f64::from);
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_output_stream(
            &config,
            move |data: &mut [i16], _| {
                let frames = data.len() / channels;
                scratch.resize(frames * CHANNELS, 0.0);
                m.pull_stereo_44100(&mut scratch);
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
                scratch.resize(frames * CHANNELS, 0.0);
                m.pull_stereo_44100(&mut scratch);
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
                scratch.resize(frames * CHANNELS, 0.0);
                m.pull_stereo_44100(&mut scratch);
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
