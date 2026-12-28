//! In-process local file and HTTP/HTTPS stream decoder powered by Symphonia + pure-Rust Opus.
use super::sink::{DrainOutcome, PushOutcome, SAMPLE_RATE, SharedMixer, catmull_rom};
use crate::{
    model::TrackInfo,
    playback::{AudioEvent, AudioUpdate, Backend},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, DecoderOptions},
    errors::Error as SymphoniaError,
    formats::{FormatOptions, Packet, SeekMode, SeekTo},
    io::{MediaSourceStream, ReadOnlySource},
    meta::{MetadataOptions, StandardTagKey},
    probe::Hint,
    units::Time,
};
use tokio::sync::mpsc;

const NO_SEEK: u64 = u64::MAX;

static HTTP_CLIENT: LazyLock<reqwest::blocking::Client> = LazyLock::new(|| {
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .user_agent(concat!("rspc/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy_url) = crate::spotify::login::proxy()
        && let Ok(proxy) = reqwest::Proxy::all(proxy_url.as_str())
    {
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .expect("default blocking HTTP client builds cleanly")
});

/// Wraps a stream reader so `stop()` aborts reads promptly instead of hanging.
struct CancelableReader<R> {
    inner: R,
    stop_flag: Arc<AtomicBool>,
}

impl<R: Read> Read for CancelableReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop_flag.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "stream cancelled",
            ));
        }
        self.inner.read(buf)
    }
}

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
                    DecodeInput::Url(url) => match open_url(&url, Arc::clone(&stop_flag)) {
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
                    hist: [[0.0; 2]; 4],
                    primed: false,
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

/// Probe duration and standard tags directly from a local audio file via Symphonia.
pub fn probe_metadata(path: &Path) -> Option<TrackInfo> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;

    let track = probed
        .format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)?;
    let duration_ms = match (track.codec_params.n_frames, track.codec_params.time_base) {
        (Some(frames), Some(tb)) => {
            let t = tb.calc_time(frames);
            t.seconds * 1000 + (t.frac * 1000.0).round() as u64
        }
        (Some(frames), None) => track
            .codec_params
            .sample_rate
            .filter(|&r| r > 0)
            .map_or(0, |r| frames * 1000 / u64::from(r)),
        _ => 0,
    };

    let mut info = TrackInfo {
        uri: Some(format!("mpd:{}", path.display())),
        name: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned(),
        duration_ms,
        is_playable: true,
        ..Default::default()
    };

    let mut apply_tags = |tags: &[symphonia::core::meta::Tag]| {
        for tag in tags {
            let val = tag.value.to_string();
            if val.is_empty() {
                continue;
            }
            match tag.std_key {
                Some(StandardTagKey::TrackTitle) => info.name = val,
                Some(StandardTagKey::Artist) => {
                    if !info.artists.contains(&val) {
                        info.artists.push(val);
                    }
                }
                Some(StandardTagKey::AlbumArtist) => {
                    if !info.album_artists.contains(&val) {
                        info.album_artists.push(val);
                    }
                }
                Some(StandardTagKey::Album) => info.album = val,
                Some(StandardTagKey::Genre) => {
                    if !info.genres.contains(&val) {
                        info.genres.push(val);
                    }
                }
                Some(StandardTagKey::Date | StandardTagKey::ReleaseDate) => {
                    if info.release_date.is_none() {
                        info.release_date = Some(val);
                    }
                }
                Some(StandardTagKey::TrackNumber) => {
                    if let Ok(n) = val.split('/').next().unwrap_or("").trim().parse() {
                        info.track_number = n;
                    }
                }
                Some(StandardTagKey::DiscNumber) => {
                    if let Ok(n) = val.split('/').next().unwrap_or("").trim().parse() {
                        info.disc_number = n;
                    }
                }
                _ => {}
            }
        }
    };

    if let Some(meta) = probed.metadata.get()
        && let Some(rev) = meta.current()
    {
        apply_tags(rev.tags());
    }
    if let Some(rev) = probed.format.metadata().current() {
        apply_tags(rev.tags());
    }
    Some(info)
}

/// Extract embedded cover art (`(mime_type, bytes)`) from a local audio file.
pub fn read_embedded_artwork(path: &Path) -> Option<(String, Vec<u8>)> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let find_visual = |visuals: &[symphonia::core::meta::Visual]| -> Option<(String, Vec<u8>)> {
        let visual = visuals.first()?;
        if visual.data.is_empty() {
            return None;
        }
        let mime = if visual.media_type.is_empty() {
            "image/jpeg".to_owned()
        } else {
            visual.media_type.clone()
        };
        Some((mime, visual.data.to_vec()))
    };
    if let Some(meta) = probed.metadata.get()
        && let Some(rev) = meta.current()
        && let Some(found) = find_visual(rev.visuals())
    {
        return Some(found);
    }
    if let Some(rev) = probed.format.metadata().current()
        && let Some(found) = find_visual(rev.visuals())
    {
        return Some(found);
    }
    None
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

enum ActiveDecoder {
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
                    Ok(_) => Ok(None),
                    Err(_) => Ok(None),
                }
            }
        }
    }
}

struct OpenedSource {
    format: Box<dyn symphonia::core::formats::FormatReader>,
    track_id: u32,
    decoder: ActiveDecoder,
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

fn open_url(url: &str, stop_flag: Arc<AtomicBool>) -> Result<OpenedSource> {
    let mut hint = Hint::new();
    if let Ok(parsed) = url::Url::parse(url)
        && let Some(ext) = Path::new(parsed.path())
            .extension()
            .and_then(|e| e.to_str())
    {
        hint.with_extension(ext);
    }
    let response = HTTP_CLIENT
        .get(url)
        .send()
        .with_context(|| format!("connecting to {url}"))?
        .error_for_status()
        .with_context(|| format!("stream rejected request for {url}"))?;
    let reader = CancelableReader {
        inner: response,
        stop_flag,
    };
    let source = ReadOnlySource::new(reader);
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
    hist: [[f32; 2]; 4],
    primed: bool,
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
pub(super) fn resample_to_stereo_44100(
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
