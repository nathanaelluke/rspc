//! In-process local file and HTTP/HTTPS stream decoder powered by Symphonia.
use super::sink::{SAMPLE_RATE, SharedMixer};
use crate::playback::{AudioEvent, AudioUpdate, Backend};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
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

enum LocalCmd {
    Seek(u64),
    Stop,
}

struct ActiveStream {
    cmd_tx: std_mpsc::Sender<LocalCmd>,
    stop_flag: Arc<AtomicBool>,
}

pub struct LocalPlayback {
    mixer: Arc<SharedMixer>,
    tx: mpsc::UnboundedSender<AudioUpdate>,
    active: parking_lot::Mutex<Option<ActiveStream>>,
    format: parking_lot::Mutex<String>,
}

impl LocalPlayback {
    pub fn new(mixer: Arc<SharedMixer>, tx: mpsc::UnboundedSender<AudioUpdate>) -> Self {
        Self {
            mixer,
            tx,
            active: parking_lot::Mutex::new(None),
            format: parking_lot::Mutex::default(),
        }
    }

    pub fn format(&self) -> String {
        self.format.lock().clone()
    }

    pub fn stop(&self) {
        if let Some(active) = self.active.lock().take() {
            active.stop_flag.store(true, Ordering::Release);
            let _ = active.cmd_tx.send(LocalCmd::Stop);
        }
        self.format.lock().clear();
    }

    pub fn seek(&self, position_ms: u64) -> Result<()> {
        let guard = self.active.lock();
        let active = guard.as_ref().context("no local track is playing")?;
        active
            .cmd_tx
            .send(LocalCmd::Seek(position_ms))
            .context("local decoder stopped")?;
        Ok(())
    }

    pub fn load(
        &self,
        uri: &str,
        request: u64,
        generation: u64,
        position_ms: u64,
        music_dir: Option<PathBuf>,
    ) -> Result<()> {
        self.stop();
        let target = resolve_source(uri, music_dir.as_deref())?;
        let (cmd_tx, cmd_rx) = std_mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        *self.active.lock() = Some(ActiveStream {
            cmd_tx,
            stop_flag: Arc::clone(&stop_flag),
        });

        let mixer = Arc::clone(&self.mixer);
        let tx = self.tx.clone();
        let format_slot = Arc::new(parking_lot::Mutex::new(String::new()));
        let format_target = Arc::clone(&format_slot);
        let self_format = self.format.lock().clone();
        let _ = self_format;

        // Share format string via callback closure? Keep it simple: update on start.
        let mixer_for_thread = mixer;
        let tx_for_err = tx.clone();
        let stop_for_thread = stop_flag;

        // Open/validate synchronously for local files so missing files fail immediately.
        let opened = open_source(target)?;
        if let Some(ref fmt_str) = opened.format_line {
            *self.format.lock() = fmt_str.clone();
        }
        let _ = format_target;

        std::thread::Builder::new()
            .name("rspc-local-decode".into())
            .spawn(move || {
                if let Err(error) = run_decode(
                    opened,
                    request,
                    generation,
                    position_ms,
                    &mixer_for_thread,
                    &cmd_rx,
                    &stop_for_thread,
                    &tx_for_err,
                ) && !stop_for_thread.load(Ordering::Acquire)
                {
                    let _ = tx_for_err.send(AudioUpdate {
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

fn open_source(target: SourceTarget) -> Result<OpenedSource> {
    let mut hint = Hint::new();
    let (mss, seekable) = match target {
        SourceTarget::File(path) => {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                hint.with_extension(ext);
            }
            let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
            (
                MediaSourceStream::new(Box::new(file), Default::default()),
                true,
            )
        }
        SourceTarget::Url(url) => {
            if let Ok(parsed) = url::Url::parse(&url)
                && let Some(ext) = Path::new(parsed.path())
                    .extension()
                    .and_then(|e| e.to_str())
            {
                hint.with_extension(ext);
            }
            let response = reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .build()?
                .get(&url)
                .send()
                .with_context(|| format!("connecting to {url}"))?
                .error_for_status()
                .with_context(|| format!("stream rejected request for {url}"))?;
            let source = ReadOnlySource::new(response);
            (
                MediaSourceStream::new(Box::new(source), Default::default()),
                false,
            )
        }
    };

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

#[allow(clippy::too_many_arguments)]
fn run_decode(
    mut opened: OpenedSource,
    request: u64,
    mut generation: u64,
    initial_position_ms: u64,
    mixer: &SharedMixer,
    cmd_rx: &std_mpsc::Receiver<LocalCmd>,
    stop_flag: &AtomicBool,
    tx: &mpsc::UnboundedSender<AudioUpdate>,
) -> Result<()> {
    if initial_position_ms > 0 && opened.seekable {
        let _ = opened.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from(initial_position_ms as f64 / 1000.0),
                track_id: Some(opened.track_id),
            },
        );
        opened.decoder.reset();
    }

    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut started = false;
    let mut last_report = Instant::now();
    let mut position_ms = initial_position_ms;
    let mut phase = 0.0_f64;
    let mut prev_frame = [0.0_f32; 2];
    let mut out_chunk = Vec::with_capacity(4096);

    loop {
        if stop_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                LocalCmd::Stop => return Ok(()),
                LocalCmd::Seek(target_ms) => {
                    if opened.seekable {
                        let _ = opened.format.seek(
                            SeekMode::Accurate,
                            SeekTo::Time {
                                time: Time::from(target_ms as f64 / 1000.0),
                                track_id: Some(opened.track_id),
                            },
                        );
                        opened.decoder.reset();
                        generation = mixer.clear();
                        position_ms = target_ms;
                        phase = 0.0;
                        let _ = tx.send(AudioUpdate {
                            backend: Backend::Mpd,
                            epoch: request,
                            event: AudioEvent::Position {
                                request,
                                position: target_ms,
                            },
                        });
                    }
                }
            }
        }

        let packet = match opened.format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                opened.decoder.reset();
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        if packet.track_id() != opened.track_id {
            continue;
        }

        if let Some(tb) = opened.time_base {
            let t = tb.calc_time(packet.ts());
            let decoded_ms = t.seconds * 1000 + (t.frac * 1000.0) as u64;
            position_ms = decoded_ms.saturating_sub(mixer.buffered_ms());
        }

        let decoded = match opened.decoder.decode(&packet) {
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

        let buf =
            sample_buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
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
            &mut phase,
            &mut prev_frame,
            &mut out_chunk,
        );

        if !started {
            started = true;
            let _ = tx.send(AudioUpdate {
                backend: Backend::Mpd,
                epoch: request,
                event: AudioEvent::State {
                    request,
                    position: position_ms,
                    playing: true,
                },
            });
            last_report = Instant::now();
        } else if last_report.elapsed() >= Duration::from_millis(500) {
            let _ = tx.send(AudioUpdate {
                backend: Backend::Mpd,
                epoch: request,
                event: AudioEvent::Position {
                    request,
                    position: position_ms,
                },
            });
            last_report = Instant::now();
        }

        if !mixer.push_f32(generation, &out_chunk) {
            return Ok(());
        }
    }

    if !started {
        let _ = tx.send(AudioUpdate {
            backend: Backend::Mpd,
            epoch: request,
            event: AudioEvent::State {
                request,
                position: position_ms,
                playing: true,
            },
        });
    }
    if mixer.wait_drained(generation) && !stop_flag.load(Ordering::Acquire) {
        let _ = tx.send(AudioUpdate {
            backend: Backend::Mpd,
            epoch: request,
            event: AudioEvent::Ended { request },
        });
    }
    Ok(())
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
