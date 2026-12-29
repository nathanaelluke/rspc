//! What plays, and which songs follow.
use super::shuffle::Shuffle;
use crate::{
    daemon::{
        options::{Mode, Options},
        queue::{Entry, Queue},
    },
    model::TrackInfo,
    playback::Backend,
};
use anyhow::Result;
use std::time::Instant;

#[derive(Clone, Copy)]
pub enum PlayTarget {
    Position(usize),
    Id(u32),
    /// The next song of the shuffle.
    Shuffled(u32),
}

impl PlayTarget {
    pub fn index(self, queue: &Queue) -> Result<usize> {
        match self {
            Self::Position(index) => Ok(index),
            Self::Id(id) | Self::Shuffled(id) => queue.index(id),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Stopped,
    Loading { since: Instant, resumed: bool },
    Playing,
    Paused,
}
impl Phase {
    pub fn loading() -> Self {
        Self::Loading {
            since: Instant::now(),
            resumed: false,
        }
    }
    pub fn is_playing(self) -> bool {
        matches!(self, Self::Playing | Self::Loading { resumed: true, .. })
    }
    pub fn loading_since(self) -> Option<Instant> {
        match self {
            Self::Loading { since, .. } => Some(since),
            _ => None,
        }
    }
    pub fn is_loading(self) -> bool {
        self.loading_since().is_some()
    }
}

/// Who plays the current song, and the number that its events have.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Source {
    pub backend: Backend,
    pub request: u64,
}

/// A song that the user has heard up to a position in milliseconds.
pub struct LeftSong {
    pub track: TrackInfo,
    pub position: u64,
    pub skipped: bool,
}

pub struct Player {
    pub queue: Queue,
    pub repeat: bool,
    pub random: bool,
    pub single: Mode,
    pub phase: Phase,
    /// The song is to be paused as soon as it has loaded.
    pub pause_requested: bool,
    /// The queue IDs of the songs that follow.
    pub pending_ids: Vec<u32>,
    pub error: String,
    pub source: Option<Source>,
    pub shuffle: Option<Shuffle>,
    /// The user asked for the next song.
    pub skipping: bool,
    /// The current song is another one than what sounds.
    pub song_left: bool,
    /// Where the song was in milliseconds, and when that was.
    position: (u64, Instant),
}

impl Player {
    pub fn new(queue: Queue, options: &Options) -> Self {
        Self {
            queue,
            repeat: options.repeat,
            random: options.random,
            single: options.single,
            phase: Phase::Stopped,
            pause_requested: false,
            pending_ids: Vec::new(),
            error: String::new(),
            source: None,
            shuffle: None,
            skipping: false,
            song_left: false,
            position: (0, Instant::now()),
        }
    }

    pub fn options(&self, volume: u8) -> Options {
        Options {
            repeat: self.repeat,
            random: self.random,
            single: self.single,
            volume: Some(volume),
        }
    }

    pub fn backend(&self) -> Option<Backend> {
        self.source.map(|source| source.backend)
    }

    pub fn duration(&self) -> u64 {
        self.queue
            .entry()
            .map_or(0, |entry| entry.track.duration_ms)
    }

    /// Streams have no duration, but a position.
    pub fn position(&self) -> u64 {
        let (position, at) = self.position;
        let position = match self.phase {
            Phase::Stopped => return 0,
            phase if phase.is_playing() => position + at.elapsed().as_millis() as u64,
            _ => position,
        };
        match self.duration() {
            0 => position,
            duration => position.min(duration),
        }
    }

    pub fn set_position(&mut self, position: u64) {
        self.position = (position, Instant::now());
    }

    pub fn request_pause(&mut self, paused: bool) {
        let resuming = self.pause_requested && !paused;
        self.pause_requested = paused;
        self.phase = match self.phase {
            Phase::Stopped => Phase::Stopped,
            Phase::Loading { since, .. } => Phase::Loading {
                since: if resuming { Instant::now() } else { since },
                resumed: !paused,
            },
            _ if !paused => Phase::Playing,
            _ => Phase::Paused,
        };
    }

    /// Nobody plays the current song any more.
    pub fn release(&mut self, phase: Phase) {
        self.phase = phase;
        self.pause_requested = false;
        self.source = None;
    }

    /// The song that would be left now.
    pub fn left_song(&self) -> Option<LeftSong> {
        if self.phase == Phase::Stopped || self.phase.is_loading() {
            return None;
        }
        Some(LeftSong {
            track: self.queue.entry()?.track.clone(),
            position: self.position(),
            skipped: self.skipping,
        })
    }

    /// The same, but only once for each song.
    pub fn leave_song(&mut self) -> Option<LeftSong> {
        let left = self.left_song();
        self.skipping = false;
        left.filter(|_| !std::mem::take(&mut self.song_left))
    }

    pub fn next_target(&self) -> Option<PlayTarget> {
        let index = self.queue.cursor().map_or(0, |index| index + 1);
        if index > 0 && self.random && self.single == Mode::Off && self.phase != Phase::Stopped {
            self.pending_ids.first().copied().map(PlayTarget::Shuffled)
        } else if index < self.queue.entries.len() {
            Some(PlayTarget::Position(index))
        } else if self.repeat && index > 0 {
            Some(PlayTarget::Position(0))
        } else {
            None
        }
    }

    /// What plays after the current song has ended.
    pub fn next_uri(&self) -> Option<String> {
        let index = self.queue.cursor()?;
        let index = if self.single != Mode::Off && self.phase != Phase::Stopped {
            self.repeat.then_some(index)?
        } else {
            self.next_target()?.index(&self.queue).ok()?
        };
        self.queue.entries.get(index)?.track.uri.clone()
    }

    pub fn previous_target(&mut self) -> PlayTarget {
        let index = self.queue.cursor().unwrap_or(0);
        match &mut self.shuffle {
            Some(shuffle) if self.random && self.phase != Phase::Stopped => shuffle
                .step_back()
                .map_or(PlayTarget::Position(index), PlayTarget::Id),
            _ => PlayTarget::Position(index.saturating_sub(1)),
        }
    }

    /// What plays instead of a current song that has been removed.
    pub fn replacement(&self) -> Option<PlayTarget> {
        if let Some(id) = self.queue.current {
            return Some(PlayTarget::Id(id));
        }
        if let Some(shuffle) = self.shuffle.as_ref().filter(|_| self.random) {
            let mut pending = shuffle.pending().iter().copied();
            let id = pending.find(|id| self.queue.index(*id).is_ok())?;
            return Some(PlayTarget::Shuffled(id));
        }
        let first = self.queue.entries.first().filter(|_| self.repeat)?;
        Some(PlayTarget::Id(first.id))
    }

    /// The songs behind the current one, or the ones that the shuffle has not played.
    pub fn unplayed(&self) -> impl Iterator<Item = &Entry> {
        let start = self.queue.cursor().map_or(0, |index| index + 1);
        let shuffle = self.shuffle.as_ref().filter(|_| self.random);
        let entries = self.queue.entries.iter().enumerate();
        let unplayed = entries.filter(move |(index, entry)| match shuffle {
            Some(shuffle) => {
                Some(entry.id) != self.queue.current && !shuffle.played.contains(&entry.id)
            }
            None => *index >= start,
        });
        unplayed.map(|(_, entry)| entry)
    }

    /// Find out which songs follow, after anything has changed.
    pub fn plan(&mut self) {
        self.pending_ids.clear();
        let index = self.queue.cursor();
        let Some(index) = index.filter(|_| self.phase != Phase::Stopped) else {
            self.shuffle = None;
            return;
        };
        if self.random {
            let shuffle = self.shuffle.get_or_insert_default();
            shuffle.sync(&self.queue, self.repeat);
            if self.single == Mode::Off {
                self.pending_ids.extend(shuffle.pending());
                return;
            }
        } else {
            self.shuffle = None;
        }
        let (before, after) = self.queue.entries.split_at(index + 1);
        let ids = |entries: &[Entry]| entries.iter().map(|entry| entry.id).collect::<Vec<_>>();
        if self.single == Mode::Off {
            self.pending_ids = ids(after);
        }
        if self.repeat {
            let from = if self.single == Mode::Off { 0 } else { index };
            self.pending_ids.extend(ids(&before[from..]));
        }
    }
}
