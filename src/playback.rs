//! Words that the player and the code that makes the sound share.
use anyhow::{Result, bail};
use tokio::sync::mpsc;

/// Where a song comes from.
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

/// The number of the request that started a song, and what happened to it.
pub type AudioUpdate = (u64, AudioEvent);
pub type Updates = mpsc::UnboundedSender<AudioUpdate>;

/// Positions are in milliseconds.
#[derive(Debug, PartialEq)]
pub enum AudioEvent {
    State {
        position: u64,
        playing: bool,
    },
    Position(u64),
    Ended,
    /// Another device or song took over the Spotify player.
    TakenOver(u64),
    Error(String),
}
