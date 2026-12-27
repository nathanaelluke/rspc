//! Events shared by the Spotify and MPD players.
use crate::model::TrackInfo;
use anyhow::{Result, bail};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Spotify,
    Mpd,
}
impl Backend {
    pub fn for_uri(uri: &str) -> Result<Self> {
        if uri.starts_with("spotify:track:") || uri.starts_with("spotify:episode:") {
            Ok(Self::Spotify)
        } else if uri.starts_with("mpd:") {
            Ok(Self::Mpd)
        } else {
            bail!("rspc cannot play this")
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Next,
    Previous,
}
#[derive(Debug)]
pub struct AudioUpdate {
    pub backend: Backend,
    pub epoch: u64,
    pub event: AudioEvent,
}
impl AudioUpdate {
    pub(crate) fn spotify(epoch: u64, event: AudioEvent) -> Self {
        Self {
            backend: Backend::Spotify,
            epoch,
            event,
        }
    }
}
#[derive(Debug)]
pub enum AudioEvent {
    State {
        request: u64,
        position: u64,
        playing: bool,
    },
    Position {
        request: u64,
        position: u64,
    },
    Ended {
        request: u64,
    },
    Error(String),
    ConnectionLost(String),
    ExternalState {
        track: TrackInfo,
        position: u64,
        playing: bool,
        stopped: bool,
    },
    Authenticated,
    Inactive,
    Volume {
        value: u8,
        observed_at: Instant,
    },
    /// `files` is false if only playlists changed.
    LibraryChanged {
        files: bool,
    },
    Metadata {
        request: u64,
        track: TrackInfo,
    },
}
