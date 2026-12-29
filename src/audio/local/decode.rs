//! Symphonia + pure-Rust Opus packet decoder loop, ReplayGain extraction,
//! and single-pass windowed-sinc resampling to the mixer's native sample rate.
use super::NO_SEEK;
use crate::{
    audio::{
        resample::SincResampler,
        sink::{DrainOutcome, PushOutcome, SAMPLE_RATE, SharedMixer},
    },
    config::Normalization,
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
    pub(super) replay_gain_db: Option<f32>,
}

/// Parse a ReplayGain dB string (e.g. `"-6.42 dB"`, `"+1.5dB"`, `"-3.0"`).
pub(super) fn parse_replay_gain_db(raw: &str) -> Option<f32> {
    let trimmed = raw
        .trim()
        .trim_end_matches(|c: char| c.is_ascii_alphabetic() || c.is_whitespace());
    let val: f32 = trimmed.parse().ok()?;
    (val.is_finite() && (-30.0..=30.0).contains(&val)).then_some(val)
}

/// Convert a file's ReplayGain tag + user normalization preference to a linear gain factor.
pub(super) fn replay_gain_linear(
    gain_db: Option<f32>,
    normalization: Option<Normalization>,
) -> f32 {
    let Some(gain_db) = gain_db else {
        return 1.0;
    };
    let pregain = match normalization {
        Some(Normalization::Off) => return 1.0,
        Some(Normalization::Quiet) => -3.0,
        Some(Normalization::Normal) | None => 0.0,
        Some(Normalization::Loud) => 3.0,
    };
    10.0_f32.powf((gain_db + pregain) / 20.0).clamp(0.1, 4.0)
}

fn extract_replay_gain(tags: &[symphonia::core::meta::Tag]) -> (Option<f32>, Option<f32>) {
    let mut track = None;
    let mut album = None;
    for tag in tags {
        let key = tag.key.to_ascii_lowercase();
        let val = tag.value.to_string();
        if key == "replaygain_track_gain" || key == "r128_track_gain" {
            if let Some(db) = parse_replay_gain_db(&val) {
                track = Some(db);
            }
        } else if (key == "replaygain_album_gain" || key == "r128_album_gain")
            && let Some(db) = parse_replay_gain_db(&val)
        {
            album = Some(db);
        }
    }
    (track, album)
}

pub(super) fn probe_source(
    hint: Hint,
    mss: MediaSourceStream,
    seekable: bool,
) -> Result<OpenedSource> {
    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("unsupported or unreadable audio format")?;
    let mut track_gain = None;
    let mut album_gain = None;
    if let Some(meta) = probed.metadata.get()
        && let Some(rev) = meta.current()
    {
        let (t, a) = extract_replay_gain(rev.tags());
        track_gain = track_gain.or(t);
        album_gain = album_gain.or(a);
    }
    if let Some(rev) = probed.format.metadata().current() {
        let (t, a) = extract_replay_gain(rev.tags());
        track_gain = track_gain.or(t);
        album_gain = album_gain.or(a);
    }
    let replay_gain_db = track_gain.or(album_gain);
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
        replay_gain_db,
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
    pub(super) gain: f32,
    pub(super) resampler: SincResampler,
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
        self.resampler.reset();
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
            let dst_rate = ctx.mixer.sample_rate();
            state.resampler.process_interleaved(
                raw,
                src_channels,
                src_rate,
                dst_rate,
                state.gain,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_gain_parses_db_and_respects_normalization_mode() {
        assert_eq!(parse_replay_gain_db("-6.0 dB"), Some(-6.0));
        assert_eq!(parse_replay_gain_db("+1.5dB"), Some(1.5));
        assert_eq!(parse_replay_gain_db("invalid"), None);
        assert!((replay_gain_linear(Some(-6.0), Some(Normalization::Off)) - 1.0).abs() < 1e-6);
        assert!((replay_gain_linear(None, Some(Normalization::Normal)) - 1.0).abs() < 1e-6);
        let normal = replay_gain_linear(Some(-6.0), Some(Normalization::Normal));
        let loud = replay_gain_linear(Some(-6.0), Some(Normalization::Loud));
        let quiet = replay_gain_linear(Some(-6.0), Some(Normalization::Quiet));
        assert!(quiet < normal && normal < loud);
        assert!((normal - 0.5011872).abs() < 1e-4);
    }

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
                gain: 1.0,
                resampler: SincResampler::new(),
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
