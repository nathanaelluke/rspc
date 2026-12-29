//! In-process local file and HTTP/HTTPS stream playback controller.
mod decode;
mod probe;

use super::sink::SharedMixer;
use crate::playback::{AudioEvent, AudioUpdate, Backend};
use anyhow::{Context, Result, ensure};
use decode::{DecodeContext, DecodeState, OpenedSource, probe_source, run_decode};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use symphonia::core::{
    io::{MediaSourceStream, ReadOnlySource},
    probe::Hint,
};
use tokio::sync::mpsc;

#[cfg(test)]
pub(in crate::audio) use decode::resample_to_stereo_44100;
pub use probe::{probe_metadata, read_embedded_artwork};

pub(super) const NO_SEEK: u64 = u64::MAX;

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
        let mixer = Arc::clone(&self.mixer);
        let tx = self.tx.clone();
        let format_slot = Arc::clone(&self.format);

        *self.active.lock() = Some(ActiveStream {
            stop_flag: Arc::clone(&stop_flag),
            fading_flag: Arc::clone(&fading_flag),
            pending_seek: Arc::clone(&pending_seek),
        });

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
