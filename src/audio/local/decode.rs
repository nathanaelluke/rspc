//! Symphonia + pure-Rust Opus packet decoder loop and Catmull-Rom input resampler.
use super::NO_SEEK;
use crate::{
    audio::sink::{DrainOutcome, PushOutcome, SAMPLE_RATE, SharedMixer, catmull_rom},
    playback::{AudioEvent, AudioUpdate, Backend},
};
use anyhow::{Context, Result};
use std::{
    io,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, DecoderOptions},
    errors::Error as SymphoniaError,
    formats::{FormatOptions, Packet, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
    units::Time,
};
use tokio::sync::mpsc;

pub(super) enum ActiveDecoder {
    Symphonia {
        decoder: Box<dyn symphonia::core::codecs::Decoder>,
        sample_buf: Option<SampleBuffer<f32>>,
    },
    Opus {
        decoder: Box<opus_decoder::OpusDecoder>,
        channels: usize,
        pcm: Vec<f32>,
    },
}

impl ActiveDecoder {
    fn reset(&mut self) {
        match self {
            Self::Symphonia { decoder, .. } => decoder.reset(),
            Self::Opus { decoder, .. } => decoder.reset(),
        }
    }

    /// Decode one packet into interleaved `f32` PCM, returning `(channels, sample_rate)`.
    fn decode_interleaved(&mut self, packet: &Packet) -> Result<Option<(&[f32], usize, u32)>> {
        match self {
            Self::Symphonia {
                decoder,
                sample_buf,
            } => {
                let decoded = match decoder.decode(packet) {
                    Ok(buf) => buf,
                    Err(SymphoniaError::DecodeError(_)) => return Ok(None),
                    Err(err) => return Err(err.into()),
                };
                let spec = *decoded.spec();
                let channels = spec.channels.count().max(1);
                let frames = decoded.frames();
                if frames == 0 {
                    return Ok(None);
                }
                let buf = sample_buf
                    .get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
                if buf.len() < frames * channels {
                    *buf = SampleBuffer::new(decoded.capacity() as u64, spec);
                }
                buf.copy_interleaved_ref(decoded);
                Ok(Some((buf.samples(), channels, spec.rate)))
            }
            Self::Opus {
                decoder,
                channels,
                pcm,
            } => {
                let needed = opus_decoder::OpusDecoder::MAX_FRAME_SIZE_48K * *channels;
                if pcm.len() < needed {
                    pcm.resize(needed, 0.0);
                }
                match decoder.decode_float(packet.buf(), pcm, false) {
                    Ok(frames) if frames > 0 => {
                        Ok(Some((&pcm[..frames * *channels], *channels, 48_000)))
                    }
                    Ok(_) | Err(_) => Ok(None),
                }
            }
        }
    }
}

pub(super) struct OpenedSource {
    pub(super) format: Box<dyn symphonia::core::formats::FormatReader>,
    pub(super) track_id: u32,
    pub(super) decoder: ActiveDecoder,
    pub(super) time_base: Option<symphonia::core::units::TimeBase>,
    pub(super) seekable: bool,
    pub(super) format_line: Option<String>,
}

pub(super) fn probe_source(
    hint: Hint,
    mss: MediaSourceStream,
    seekable: bool,
) -> Result<OpenedSource> {
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("unsupported or unreadable audio format")?;
    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .context("no audio track found in media")?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let sample_rate = params.sample_rate.unwrap_or(SAMPLE_RATE);
    let channels = params.channels.map(|c| c.count()).unwrap_or(2).max(1);
    let bits = params.bits_per_sample.unwrap_or(16);
    let time_base = params.time_base;
    let decoder = if params.codec == CODEC_TYPE_OPUS {
        let ch = channels.clamp(1, 2);
        let opus = opus_decoder::OpusDecoder::new(48_000, ch)
            .map_err(|e| anyhow::anyhow!("initializing Opus decoder: {e}"))?;
        ActiveDecoder::Opus {
            decoder: Box::new(opus),
            channels: ch,
            pcm: Vec::new(),
        }
    } else {
        let dec = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .context("unsupported audio codec")?;
        ActiveDecoder::Symphonia {
            decoder: dec,
            sample_buf: None,
        }
    };
    let format_line = Some(format!("audio: {sample_rate}:{bits}:{channels}\n"));
    Ok(OpenedSource {
        format,
        track_id,
        decoder,
        time_base,
        seekable,
        format_line,
    })
}

pub(super) struct DecodeContext<'a> {
    pub(super) mixer: &'a SharedMixer,
    pub(super) stop_flag: &'a AtomicBool,
    pub(super) fading_flag: &'a AtomicBool,
    pub(super) pending_seek: &'a AtomicU64,
    pub(super) tx: &'a mpsc::UnboundedSender<AudioUpdate>,
}

pub(super) struct DecodeState {
    pub(super) opened: OpenedSource,
    pub(super) request: u64,
    pub(super) generation: u64,
    pub(super) position_ms: u64,
    pub(super) phase: f64,
    pub(super) hist: [[f32; 2]; 4],
    pub(super) primed: bool,
}

impl DecodeState {
    fn apply_seek(&mut self, target_ms: u64, ctx: &DecodeContext<'_>) -> bool {
        if !self.opened.seekable || ctx.fading_flag.load(Ordering::Acquire) {
            return true;
        }
        let _ = self.opened.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from(target_ms as f64 / 1000.0),
                track_id: Some(self.opened.track_id),
            },
        );
        let Some(generation) = ctx.mixer.clear_if_current(self.generation) else {
            return false;
        };
        self.opened.decoder.reset();
        self.generation = generation;
        self.position_ms = target_ms;
        self.phase = 0.0;
        self.hist = [[0.0; 2]; 4];
        self.primed = false;
        let _ = ctx.tx.send(AudioUpdate {
            backend: Backend::Mpd,
            epoch: self.request,
            event: AudioEvent::Position {
                request: self.request,
                position: target_ms,
            },
        });
        true
    }
}

pub(super) fn run_decode(mut state: DecodeState, ctx: &DecodeContext<'_>) -> Result<()> {
    if state.position_ms > 0 && state.opened.seekable {
        let _ = state.opened.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from(state.position_ms as f64 / 1000.0),
                track_id: Some(state.opened.track_id),
            },
        );
        state.opened.decoder.reset();
    }

    let mut started = false;
    let mut last_report = Instant::now();
    let mut out_chunk = Vec::with_capacity(4096);

    let interrupted = || {
        ctx.stop_flag.load(Ordering::Acquire)
            || (!ctx.fading_flag.load(Ordering::Acquire)
                && ctx.pending_seek.load(Ordering::Acquire) != NO_SEEK)
    };

    'playback: loop {
        loop {
            if ctx.stop_flag.load(Ordering::Acquire) {
                return Ok(());
            }
            let seek_to = ctx.pending_seek.swap(NO_SEEK, Ordering::AcqRel);
            if seek_to != NO_SEEK && !state.apply_seek(seek_to, ctx) {
                return Ok(());
            }

            let packet = match state.opened.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof
                        || err.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(SymphoniaError::ResetRequired) => {
                    state.opened.decoder.reset();
                    continue;
                }
                Err(err) => return Err(err.into()),
            };

            if packet.track_id() != state.opened.track_id {
                continue;
            }

            if let Some(tb) = state.opened.time_base {
                let t = tb.calc_time(packet.ts());
                let decoded_ms = t.seconds * 1000 + (t.frac * 1000.0) as u64;
                state.position_ms = decoded_ms.saturating_sub(ctx.mixer.buffered_ms());
            }

            let Some((raw, src_channels, src_rate)) =
                state.opened.decoder.decode_interleaved(&packet)?
            else {
                continue;
            };

            out_chunk.clear();
            resample_to_stereo_44100(
                raw,
                src_channels,
                src_rate,
                &mut state.phase,
                &mut state.hist,
                &mut state.primed,
                &mut out_chunk,
            );

            if !ctx.fading_flag.load(Ordering::Acquire) {
                if !started {
                    started = true;
                    let _ = ctx.tx.send(AudioUpdate {
                        backend: Backend::Mpd,
                        epoch: state.request,
                        event: AudioEvent::State {
                            request: state.request,
                            position: state.position_ms,
                            playing: true,
                        },
                    });
                    last_report = Instant::now();
                } else if last_report.elapsed() >= Duration::from_millis(500) {
                    let _ = ctx.tx.send(AudioUpdate {
                        backend: Backend::Mpd,
                        epoch: state.request,
                        event: AudioEvent::Position {
                            request: state.request,
                            position: state.position_ms,
                        },
                    });
                    last_report = Instant::now();
                }
            }

            match ctx
                .mixer
                .push_f32_until(state.generation, &out_chunk, interrupted)
            {
                PushOutcome::Pushed => {}
                PushOutcome::Interrupted => continue,
                PushOutcome::Superseded => return Ok(()),
            }
        }

        if ctx.stop_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        if !started && !ctx.fading_flag.load(Ordering::Acquire) {
            started = true;
            let _ = ctx.tx.send(AudioUpdate {
                backend: Backend::Mpd,
                epoch: state.request,
                event: AudioEvent::State {
                    request: state.request,
                    position: state.position_ms,
                    playing: true,
                },
            });
        }
        if ctx.fading_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        match ctx.mixer.wait_drained_until(state.generation, interrupted) {
            DrainOutcome::Drained => {
                if !ctx.stop_flag.load(Ordering::Acquire)
                    && !ctx.fading_flag.load(Ordering::Acquire)
                {
                    let _ = ctx.tx.send(AudioUpdate {
                        backend: Backend::Mpd,
                        epoch: state.request,
                        event: AudioEvent::Ended {
                            request: state.request,
                        },
                    });
                }
                return Ok(());
            }
            DrainOutcome::Interrupted => {
                if ctx.stop_flag.load(Ordering::Acquire) {
                    return Ok(());
                }
                continue 'playback;
            }
            DrainOutcome::Superseded => return Ok(()),
        }
    }
}

/// 4-point Catmull-Rom cubic resampler from any source sample rate to 44.1 kHz stereo.
pub(in crate::audio) fn resample_to_stereo_44100(
    input: &[f32],
    channels: usize,
    src_rate: u32,
    phase: &mut f64,
    hist: &mut [[f32; 2]; 4],
    primed: &mut bool,
    out: &mut Vec<f32>,
) {
    let frame_at = |i: usize| -> [f32; 2] {
        let base = i * channels;
        if channels == 1 {
            let s = input[base];
            [s, s]
        } else {
            [input[base], input[base + 1]]
        }
    };
    let total_frames = input.len() / channels;
    if total_frames == 0 {
        return;
    }
    if src_rate == SAMPLE_RATE {
        out.reserve(total_frames * 2);
        for i in 0..total_frames {
            let f = frame_at(i);
            out.push(f[0]);
            out.push(f[1]);
        }
        let last = frame_at(total_frames - 1);
        *hist = [last; 4];
        *primed = true;
        return;
    }
    if !*primed {
        let first = frame_at(0);
        *hist = [first; 4];
        *primed = true;
    }
    let step = f64::from(src_rate) / f64::from(SAMPLE_RATE);
    let mut pos = *phase;
    let mut cursor = 0_usize;
    while pos < total_frames as f64 {
        let target = pos as usize;
        while cursor <= target && cursor < total_frames {
            let next = frame_at(cursor);
            hist[0] = hist[1];
            hist[1] = hist[2];
            hist[2] = hist[3];
            hist[3] = next;
            cursor += 1;
        }
        let t = (pos - target as f64) as f32;
        out.push(catmull_rom(hist[0][0], hist[1][0], hist[2][0], hist[3][0], t).clamp(-1.0, 1.0));
        out.push(catmull_rom(hist[0][1], hist[1][1], hist[2][1], hist[3][1], t).clamp(-1.0, 1.0));
        pos += step;
    }
    while cursor < total_frames {
        let next = frame_at(cursor);
        hist[0] = hist[1];
        hist[1] = hist[2];
        hist[2] = hist[3];
        hist[3] = next;
        cursor += 1;
    }
    *phase = pos - total_frames as f64;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superseded_seek_preserves_new_track_and_emits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("seek.wav");
        crate::audio::tests::write_test_wav(&wav, SAMPLE_RATE as usize, 440.0);
        for crossfade in [false, true] {
            let mixer = SharedMixer::new_manual();
            let generation = mixer.begin_hard_cut();
            let mut state = DecodeState {
                opened: super::super::open_file(&wav).unwrap(),
                request: 1,
                generation,
                position_ms: 0,
                phase: 0.0,
                hist: [[0.0; 2]; 4],
                primed: false,
            };
            let (tx, mut rx) = mpsc::unbounded_channel();
            let ctx = DecodeContext {
                mixer: &mixer,
                stop_flag: &AtomicBool::new(false),
                fading_flag: &AtomicBool::new(false),
                pending_seek: &AtomicU64::new(250),
                tx: &tx,
            };
            let current = if crossfade {
                mixer.begin_crossfade(1)
            } else {
                mixer.begin_hard_cut()
            };
            assert!(mixer.push_f32(current, &[0.5; 882]));
            assert!(!state.apply_seek(250, &ctx));
            assert_eq!(mixer.generation(), current);
            assert_eq!(mixer.buffered_ms(), 10);
            assert!(rx.try_recv().is_err());
            assert!(mixer.clear_if_current(current).is_some());
        }
    }
}
