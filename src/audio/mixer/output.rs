//! The audio device.
use super::{CHANNELS, Mixer};
use anyhow::{Context, Result, bail};
use cpal::{
    FromSample, SampleFormat, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use std::{
    sync::{Arc, atomic::Ordering::Relaxed, mpsc::Sender},
    time::Duration,
};

const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Play until the mixer closes. Reports whether the device could be opened.
pub fn run(mixer: &Arc<Mixer>, ready: &Sender<Result<()>>) {
    if mixer.silent {
        let _ = ready.send(Ok(()));
        let mut samples = vec![0.0; mixer.rate() as usize / 50 * CHANNELS];
        while !mixer.closed.load(Relaxed) {
            mixer.read(&mut samples);
            std::thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    // Streams cannot move to another thread on every system, so this one owns it.
    let mut stream = match open(mixer) {
        Ok(stream) => Some(stream),
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let mut delay = RETRY_DELAY;
    while !mixer.closed.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
        if !mixer.reopen.swap(false, Relaxed) {
            continue;
        }
        drop(stream.take());
        std::thread::sleep(delay);
        match open(mixer) {
            Ok(new) => {
                stream = Some(new);
                delay = RETRY_DELAY;
            }
            Err(error) => {
                log::warn!("cannot open the audio device again: {error:#}");
                delay = (delay * 2).min(Duration::from_secs(5));
                mixer.reopen.store(true, Relaxed);
            }
        }
    }
}

fn open(mixer: &Arc<Mixer>) -> Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = match &*mixer.device.lock() {
        Some(name) => host
            .output_devices()?
            .find(|device| device.name().is_ok_and(|other| other == *name))
            .with_context(|| format!("there is no audio device {name:?}"))?,
        None => host
            .default_output_device()
            .context("there is no audio device")?,
    };
    let config = device.default_output_config()?;
    mixer.set_rate(config.sample_rate().0);
    let stream = match config.sample_format() {
        SampleFormat::F32 => stream::<f32>(mixer, &device, &config.into()),
        SampleFormat::F64 => stream::<f64>(mixer, &device, &config.into()),
        SampleFormat::I16 => stream::<i16>(mixer, &device, &config.into()),
        SampleFormat::I32 => stream::<i32>(mixer, &device, &config.into()),
        SampleFormat::U16 => stream::<u16>(mixer, &device, &config.into()),
        other => bail!("the audio device wants unknown samples ({other})"),
    }?;
    stream.play()?;
    log::info!("playing to {}", device.name().unwrap_or_default());
    Ok(stream)
}

fn stream<T: SizedSample + FromSample<f32>>(
    mixer: &Arc<Mixer>,
    device: &cpal::Device,
    config: &cpal::StreamConfig,
) -> Result<cpal::Stream> {
    let channels = usize::from(config.channels);
    let (source, broken) = (Arc::clone(mixer), Arc::clone(mixer));
    let mut stereo = Vec::new();
    let play = move |out: &mut [T], _: &_| {
        stereo.resize(out.len() / channels * CHANNELS, 0.0);
        source.read(&mut stereo);
        let frames = stereo.as_chunks::<CHANNELS>().0;
        for (out, &[left, right]) in out.chunks_exact_mut(channels).zip(frames) {
            if let [out] = out {
                *out = T::from_sample(0.5 * (left + right));
            } else {
                out.fill(T::EQUILIBRIUM);
                out[0] = T::from_sample(left);
                out[1] = T::from_sample(right);
            }
        }
    };
    let failed = move |error| {
        log::warn!("the audio device failed: {error}");
        broken.reopen.store(true, Relaxed);
    };
    Ok(device.build_output_stream(config, play, failed, None)?)
}
