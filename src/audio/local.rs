//! In-process local file and HTTP/HTTPS stream decoder powered by Symphonia.
use super::sink::{DrainOutcome, PushOutcome, SAMPLE_RATE, SharedMixer};
use crate::playback::{AudioEvent, AudioUpdate, Backend};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, DecoderOptions},
    errors::Error as SymphoniaError,
    formats::{FormatOptions, SeekMode, SeekTo},
    io::{MediaSourceStream, ReadOnlySource},
    meta::MetadataOptions,
    probe::Hint,
    units::Time,
};
use tokio::sync::mpsc;

const NO_SEEK: u64 = u64::MAX;

struct ActiveStream {
    stop_flag: Arc<AtomicBool>,
    fading_flag: Arc<AtomicBool>,
    pending_seek: Arc<AtomicU64>,
}

impl ActiveStream {
    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

pub struct LocalPlayback {
    mixer: Arc<SharedMixer>,
    tx: mpsc::UnboundedSender<AudioUpdate>,
    active: parking_lot::Mutex<Option<ActiveStream>>,
    fading: parking_lot::Mutex<Option<ActiveStream>>,
    format: Arc<parking_lot::Mutex<String>>,
}

impl LocalPlayback {
    pub fn new(mixer: Arc<SharedMixer>, tx: mpsc::UnboundedSender<AudioUpdate>) -> Self {
        Self {
            mixer,
            tx,
            active: parking_lot::Mutex::new(None),
            fading: parking_lot::Mutex::new(None),
            format: Arc::new(parking_lot::Mutex::default()),
        }
    }

    pub fn format(&self) -> String {
        self.format.lock().clone()
    }

    /// Stop active and fading local decoders immediately.
    pub fn stop(&self) {
        if let Some(active) = self.active.lock().take() {
            active.stop();
        }
        if let Some(fading) = self.fading.lock().take() {
            fading.stop();
        }
        self.format.lock().clear();
        self.mixer.wake_writers();
    }

    /// Move the active local decoder into the fading slot so it keeps feeding
    /// the outgoing crossfade tail silently (without emitting state events).
    pub fn handoff_to_fading(&self) {
        if let Some(old_fading) = self.fading.lock().take() {
            old_fading.stop();
        }
        if let Some(active) = self.active.lock().take() {
            active.fading_flag.store(true, Ordering::Release);
            *self.fading.lock() = Some(active);
        }
    }

    pub fn seek(&self, position_ms: u64) -> Result<()> {
        let guard = self.active.lock();
        let active = guard.as_ref().context("no local track is playing")?;
        active.pending_seek.store(position_ms, Ordering::Release);
        drop(guard);
        self.mixer.wake_writers();
        Ok(())
    }

    pub fn load(
        &self,
        uri: &str,
        request: u64,
        generation: u64,
        position_ms: u64,
        music_dir: Option<PathBuf>,
        preserve_fading: bool,
    ) -> Result<()> {
        if preserve_fading {
            self.handoff_to_fading();
        } else {
            self.stop();
        }
        let target = resolve_source(uri, music_dir.as_deref())?;
        // Local files validate/open eagerly so missing files return an immediate
        // error. HTTP streams open on the decoder thread so they never block
        // the async executor or `Engine::control`.
        let initial = match target {
            SourceTarget::File(path) => {
                let opened = open_file(&path)?;
                if let Some(ref line) = opened.format_line {
                    *self.format.lock() = line.clone();
                }
                DecodeInput::Opened(opened)
            }
            SourceTarget::Url(url) => {
                self.format.lock().clear();
                DecodeInput::Url(url)
            }
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let fading_flag = Arc::new(AtomicBool::new(false));
        let pending_seek = Arc::new(AtomicU64::new(NO_SEEK));
        let mixer = Arc::clone(&self.mixer);
        let tx = self.tx.clone();
        let format_slot = Arc::clone(&self.format);

        let stream = ActiveStream {
            stop_flag: Arc::clone(&stop_flag),
            fading_flag: Arc::clone(&fading_flag),
            pending_seek: Arc::clone(&pending_seek),
        };
        *self.active.lock() = Some(stream);

        std::thread::Builder::new()
            .name("rspc-local-decode".into())
            .spawn(move || {
                let opened = match initial {
                    DecodeInput::Opened(opened) => opened,
                    DecodeInput::Url(url) => match open_url(&url) {
                        Ok(opened) => {
                            if !stop_flag.load(Ordering::Acquire)
                                && !fading_flag.load(Ordering::Acquire)
                                && let Some(ref line) = opened.format_line
                            {
                                *format_slot.lock() = line.clone();
                            }
                            opened
                        }
                        Err(error) => {
                            if !stop_flag.load(Ordering::Acquire)
                                && !fading_flag.load(Ordering::Acquire)
                            {
                                let _ = tx.send(AudioUpdate {
                                    backend: Backend::Mpd,
                                    epoch: request,
                                    event: AudioEvent::Error(format!("{error:#}")),
                                });
                            }
                            return;
                        }
                    },
                };
                let ctx = DecodeContext {
                    mixer: &mixer,
                    stop_flag: &stop_flag,
                    fading_flag: &fading_flag,
                    pending_seek: &pending_seek,
                    tx: &tx,
                };
                let state = DecodeState {
                    opened,
                    request,
                    generation,
                    position_ms,
                    phase: 0.0,
                    prev_frame: [0.0, 0.0],
                };
                if let Err(error) = run_decode(state, &ctx)
                    && !stop_flag.load(Ordering::Acquire)
                    && !fading_flag.load(Ordering::Acquire)
                {
                    let _ = tx.send(AudioUpdate {
                        backend: Backend::Mpd,
                        epoch: request,
                        event: AudioEvent::Error(format!("{error:#}")),
                    });
                }
            })
            .context("spawn local decoder thread")?;
        Ok(())
    }
}

enum SourceTarget {
    File(PathBuf),
    Url(String),
}

enum DecodeInput {
    Opened(OpenedSource),
    Url(String),
}

fn resolve_source(uri: &str, music_dir: Option<&Path>) -> Result<SourceTarget> {
    let raw = uri.strip_prefix("mpd:").unwrap_or(uri);
    ensure!(!raw.is_empty(), "empty local audio URI");
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Ok(SourceTarget::Url(raw.to_owned()));
    }
    let path = if raw.starts_with("file://") {
        url::Url::parse(raw)
            .context("invalid file:// URL")?
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("invalid local file path"))?
    } else if raw.starts_with('/') {
        PathBuf::from(raw)
    } else if let Some(dir) = music_dir {
        dir.join(raw)
    } else {
        anyhow::bail!(
            "cannot locate {raw:?}: configure `mpd.music_directory` or connect to MPD over a Unix socket"
        );
    };
    ensure!(
        path.is_file(),
        "local audio file not found: {}",
        path.display()
    );
    Ok(SourceTarget::File(path))
}

struct OpenedSource {
    format: Box<dyn symphonia::core::formats::FormatReader>,
    track_id: u32,
    decoder: Box<dyn symphonia::core::codecs::Decoder>,
    time_base: Option<symphonia::core::units::TimeBase>,
    seekable: bool,
    format_line: Option<String>,
}

fn open_file(path: &Path) -> Result<OpenedSource> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    probe_source(hint, mss, true)
}

fn open_url(url: &str) -> Result<OpenedSource> {
    let mut hint = Hint::new();
    if let Ok(parsed) = url::Url::parse(url)
        && let Some(ext) = Path::new(parsed.path())
            .extension()
            .and_then(|e| e.to_str())
    {
        hint.with_extension(ext);
    }
    let response = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()?
        .get(url)
        .send()
        .with_context(|| format!("connecting to {url}"))?
        .error_for_status()
        .with_context(|| format!("stream rejected request for {url}"))?;
    let source = ReadOnlySource::new(response);
    let mss = MediaSourceStream::new(Box::new(source), Default::default());
    probe_source(hint, mss, false)
}

fn probe_source(hint: Hint, mss: MediaSourceStream, seekable: bool) -> Result<OpenedSource> {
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
    let decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .context("unsupported audio codec")?;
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

struct DecodeContext<'a> {
    mixer: &'a SharedMixer,
    stop_flag: &'a AtomicBool,
    fading_flag: &'a AtomicBool,
    pending_seek: &'a AtomicU64,
    tx: &'a mpsc::UnboundedSender<AudioUpdate>,
}

struct DecodeState {
    opened: OpenedSource,
    request: u64,
    generation: u64,
    position_ms: u64,
    phase: f64,
    prev_frame: [f32; 2],
}

impl DecodeState {
    fn apply_seek(&mut self, target_ms: u64, ctx: &DecodeContext<'_>) {
        if !self.opened.seekable || ctx.fading_flag.load(Ordering::Acquire) {
            return;
        }
        let _ = self.opened.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from(target_ms as f64 / 1000.0),
                track_id: Some(self.opened.track_id),
            },
        );
        self.opened.decoder.reset();
        self.generation = ctx.mixer.clear();
        self.position_ms = target_ms;
        self.phase = 0.0;
        self.prev_frame = [0.0, 0.0];
        let _ = ctx.tx.send(AudioUpdate {
            backend: Backend::Mpd,
            epoch: self.request,
            event: AudioEvent::Position {
                request: self.request,
                position: target_ms,
            },
        });
    }
}

fn run_decode(mut state: DecodeState, ctx: &DecodeContext<'_>) -> Result<()> {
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

    let mut sample_buf: Option<SampleBuffer<f32>> = None;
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
            if seek_to != NO_SEEK {
                state.apply_seek(seek_to, ctx);
            }

            let packet = match state.opened.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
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

            let decoded = match state.opened.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(err) => return Err(err.into()),
            };

            let spec = *decoded.spec();
            let src_rate = spec.rate;
            let src_channels = spec.channels.count().max(1);
            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }

            let buf = sample_buf
                .get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
            if buf.len() < frames * src_channels {
                *buf = SampleBuffer::new(decoded.capacity() as u64, spec);
            }
            buf.copy_interleaved_ref(decoded);
            let raw = buf.samples();

            out_chunk.clear();
            resample_to_stereo_44100(
                raw,
                src_channels,
                src_rate,
                &mut state.phase,
                &mut state.prev_frame,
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
                // A seek arrived while draining near EOF; resume decoding from the new position.
                continue 'playback;
            }
            DrainOutcome::Superseded => return Ok(()),
        }
    }
}

fn resample_to_stereo_44100(
    input: &[f32],
    channels: usize,
    src_rate: u32,
    phase: &mut f64,
    prev: &mut [f32; 2],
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
        *prev = frame_at(total_frames - 1);
        return;
    }
    let step = f64::from(src_rate) / f64::from(SAMPLE_RATE);
    let mut pos = *phase;
    while pos < total_frames as f64 {
        let idx = pos as usize;
        let frac = (pos - idx as f64) as f32;
        let a = if idx == 0 { *prev } else { frame_at(idx - 1) };
        let b = frame_at(idx);
        out.push(a[0] + (b[0] - a[0]) * frac);
        out.push(a[1] + (b[1] - a[1]) * frac);
        pos += step;
    }
    *phase = pos - total_frames as f64;
    *prev = frame_at(total_frames - 1);
}
