//! Plays local files and web streams.
mod decode;
mod stream;
mod tags;

use super::{mixer::Mixer, resample::Resampler};
use crate::{
    config::Normalization,
    playback::{AudioEvent, Updates},
};
use anyhow::{Context, Result, anyhow, ensure};
use decode::{Song, Source};
use parking_lot::Mutex;
use std::{
    fs::File,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};
use tokio::task::AbortHandle;

pub use tags::{cover, info};

/// How to reach the thread that decodes a song.
#[derive(Default)]
struct Control {
    stopped: AtomicBool,
    /// Another song fades in, so nobody wants to know about this one.
    fading: AtomicBool,
    /// In milliseconds.
    seek_to: Mutex<Option<u64>>,
    download: Mutex<Option<AbortHandle>>,
}

impl Control {
    fn stop(&self) {
        self.stopped.store(true, Relaxed);
        if let Some(download) = self.download.lock().take() {
            download.abort();
        }
    }
    fn is_stopped(&self) -> bool {
        self.stopped.load(Relaxed)
    }
    fn is_audible(&self) -> bool {
        !self.is_stopped() && !self.fading.load(Relaxed)
    }
    fn is_interrupted(&self) -> bool {
        self.is_stopped() || (self.is_audible() && self.seek_to.lock().is_some())
    }
}

/// A song that can start.
pub enum Prepared {
    /// Opened early, so that a missing file does not interrupt the last song.
    File(Box<Source>),
    /// Connecting can take long, so the decoder's thread does it.
    Url(String),
}

pub fn prepare(uri: &str, music_directory: Option<PathBuf>) -> Result<Prepared> {
    let name = uri.strip_prefix("mpd:").unwrap_or(uri);
    if name.starts_with("http://") || name.starts_with("https://") {
        return Ok(Prepared::Url(name.to_owned()));
    }
    let path = if name.starts_with("file://") {
        let path = url::Url::parse(name)?.to_file_path();
        path.map_err(|()| anyhow!("this is not the address of a file"))?
    } else if name.starts_with('/') {
        PathBuf::from(name)
    } else {
        let directory = music_directory
            .context("rspc does not know where MPD's files are. Set `mpd.music_directory`")?;
        directory.join(name)
    };
    ensure!(path.is_file(), "local file not found: {}", path.display());
    let source = Source::open(Box::new(File::open(&path)?), true);
    let source = source.with_context(|| format!("could not open {}", path.display()))?;
    Ok(Prepared::File(Box::new(source)))
}

/// Where and how a song starts.
pub struct Start {
    pub request: u64,
    pub generation: u64,
    /// In milliseconds.
    pub position: u64,
    pub normalization: Option<Normalization>,
}

pub struct LocalPlayer {
    mixer: Arc<Mixer>,
    updates: Updates,
    current: Mutex<Option<Arc<Control>>>,
    fading: Mutex<Option<Arc<Control>>>,
}

impl LocalPlayer {
    pub fn new(mixer: Arc<Mixer>, updates: Updates) -> Self {
        Self {
            mixer,
            updates,
            current: Mutex::default(),
            fading: Mutex::default(),
        }
    }

    pub fn stop(&self) {
        for slot in [&self.current, &self.fading] {
            if let Some(song) = slot.lock().take() {
                song.stop();
            }
        }
        self.mixer.wake();
    }

    /// Keep the current song only until it has faded out.
    pub fn fade_out(&self) {
        let current = self.current.lock().take();
        if let Some(song) = &current {
            song.fading.store(true, Relaxed);
        }
        if let Some(old) = std::mem::replace(&mut *self.fading.lock(), current) {
            old.stop();
        }
    }

    pub fn seek(&self, position: u64) {
        if let Some(song) = &*self.current.lock() {
            *song.seek_to.lock() = Some(position);
        }
        self.mixer.wake();
    }

    pub fn play(&self, prepared: Prepared, start: Start) {
        let control = Arc::new(Control::default());
        *self.current.lock() = Some(Arc::clone(&control));
        let (mixer, updates) = (Arc::clone(&self.mixer), self.updates.clone());
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let request = start.request;
            let played = match prepared {
                Prepared::File(source) => Ok(*source),
                Prepared::Url(url) => stream::open(&url, &control, &runtime),
            }
            .and_then(|source| {
                let song = Song {
                    gain: source.gain(start.normalization),
                    source,
                    start,
                    resampler: Resampler::default(),
                    reported: None,
                    control: &control,
                    mixer: &mixer,
                    updates: &updates,
                };
                song.play()
            });
            if let Err(error) = played
                && control.is_audible()
            {
                let _ = updates.send((request, AudioEvent::Error(format!("{error:#}"))));
            }
            control.stop();
        });
    }
}
