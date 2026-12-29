//! In-process local file and HTTP/HTTPS stream playback controller.
mod decode;
mod probe;
mod stream;

use super::{resample::SincResampler, sink::SharedMixer};
use crate::{
    config::Normalization,
    playback::{AudioEvent, AudioUpdate, Backend},
};
use anyhow::{Context, Result, ensure};
use decode::{
    DecodeContext, DecodeState, OpenedSource, probe_source, replay_gain_linear, run_decode,
};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use symphonia::core::{io::MediaSourceStream, probe::Hint};
use tokio::{sync::mpsc, task::AbortHandle};

pub use probe::{probe_metadata, read_embedded_artwork};

pub(super) const NO_SEEK: u64 = u64::MAX;

struct ActiveStream {
    stop_flag: Arc<AtomicBool>,
    fading_flag: Arc<AtomicBool>,
    pending_seek: Arc<AtomicU64>,
    network_abort: Arc<parking_lot::Mutex<Option<AbortHandle>>>,
}

impl ActiveStream {
    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(abort) = self.network_abort.lock().take() {
            abort.abort();
        }
    }
}

pub struct LocalPlayback {
    mixer: Arc<SharedMixer>,
    tx: mpsc::UnboundedSender<AudioUpdate>,
    http: reqwest::Client,
    active: parking_lot::Mutex<Option<ActiveStream>>,
    fading: parking_lot::Mutex<Option<ActiveStream>>,
    format: Arc<parking_lot::Mutex<String>>,
}

impl LocalPlayback {
    pub fn new(mixer: Arc<SharedMixer>, tx: mpsc::UnboundedSender<AudioUpdate>) -> Self {
        Self {
            mixer,
            tx,
            http: stream::build_http_client(),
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

    pub(super) fn prepare(uri: &str, music_dir: Option<&Path>) -> Result<PreparedLocal> {
        let target = resolve_source(uri, music_dir)?;
        // Local files validate/open eagerly so missing or corrupt files return
        // an immediate error before touching the mixer or fading track. HTTP
        // streams open on the decoder thread so they never block Tokio.
        let input = match target {
            SourceTarget::File(path) => DecodeInput::Opened(open_file(&path)?),
            SourceTarget::Url(url) => DecodeInput::Url(url),
        };
        Ok(PreparedLocal { input })
    }

    pub(super) fn start_prepared(
        &self,
        prepared: PreparedLocal,
        request: u64,
        generation: u64,
        position_ms: u64,
        preserve_fading: bool,
        normalization: Option<Normalization>,
    ) -> Result<()> {
        if preserve_fading {
            self.handoff_to_fading();
        } else {
            self.stop();
        }
        match &prepared.input {
            DecodeInput::Opened(opened) => {
                if let Some(ref line) = opened.format_line {
                    *self.format.lock() = line.clone();
                } else {
                    self.format.lock().clear();
                }
            }
            DecodeInput::Url(_) => self.format.lock().clear(),
        }
        let initial = prepared.input;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let fading_flag = Arc::new(AtomicBool::new(false));
        let pending_seek = Arc::new(AtomicU64::new(NO_SEEK));
        let network_abort = Arc::new(parking_lot::Mutex::new(None));
        let mixer = Arc::clone(&self.mixer);
        let tx = self.tx.clone();
        let format_slot = Arc::clone(&self.format);
        let runtime = tokio::runtime::Handle::current();
        let abort_slot = Arc::clone(&network_abort);
        let http = self.http.clone();

        *self.active.lock() = Some(ActiveStream {
            stop_flag: Arc::clone(&stop_flag),
            fading_flag: Arc::clone(&fading_flag),
            pending_seek: Arc::clone(&pending_seek),
            network_abort,
        });

        std::thread::Builder::new()
            .name("rspc-local-decode".into())
            .spawn(move || {
                let opened = match initial {
                    DecodeInput::Opened(opened) => opened,
                    DecodeInput::Url(url) => {
                        match stream::open_url(&url, Arc::clone(&stop_flag), &runtime, http) {
                            Ok((opened, abort)) => {
                                if stop_flag.load(Ordering::Acquire) {
                                    abort.abort();
                                    return;
                                }
                                *abort_slot.lock() = Some(abort);
                                if !fading_flag.load(Ordering::Acquire)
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
                        }
                    }
                };
                let ctx = DecodeContext {
                    mixer: &mixer,
                    stop_flag: &stop_flag,
                    fading_flag: &fading_flag,
                    pending_seek: &pending_seek,
                    tx: &tx,
                };
                let gain = replay_gain_linear(opened.replay_gain_db, normalization);
                let state = DecodeState {
                    opened,
                    request,
                    generation,
                    position_ms,
                    gain,
                    resampler: SincResampler::new(),
                };
                let outcome = run_decode(state, &ctx);
                if let Some(abort) = abort_slot.lock().take() {
                    abort.abort();
                }
                if let Err(error) = outcome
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

pub(super) struct PreparedLocal {
    input: DecodeInput,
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
            "cannot locate {raw:?}: set `mpd.music_directory` to the local path of the MPD library"
        );
    };
    ensure!(
        path.is_file(),
        "local audio file not found: {}",
        path.display()
    );
    Ok(SourceTarget::File(path))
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
