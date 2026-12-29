//! Pure playback and queue state machine.
use super::{PlayTarget, shuffle::Shuffle};
use crate::{
    daemon::{
        options::{Mode, Options},
        queue::{Entry, Queue},
    },
    model::TrackInfo,
    playback::Backend,
};
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct Playback {
    pub entry: Option<Entry>,
    pub position_ms: u64,
    pub playing: bool,
    pub stopped: bool,
    pub volume: u8,
    pub error: String,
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
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::daemon) enum Source {
    Nobody,
    Rspc {
        backend: Backend,
        request: Option<u64>,
    },
}

pub(super) struct LeftSong {
    pub(super) track: TrackInfo,
    pub(super) position_ms: u64,
    pub(super) skipped: bool,
}

pub struct Player {
    pub queue: Queue,
    pub repeat: bool,
    pub random: bool,
    pub single: Mode,
    pub phase: Phase,
    pub(super) pause_requested: bool,
    pub volume: u8,
    pub position_ms: u64,
    pub last_tick: Instant,
    pub pending_ids: Vec<u32>,
    pub error: String,
    pub(in crate::daemon) source: Source,
    pub(super) shuffle: Option<Shuffle>,
    pub(super) skipping: bool,
    pub(super) song_left: bool,
}

impl Player {
    pub fn backend(&self) -> Option<Backend> {
        match self.source {
            Source::Nobody => None,
            Source::Rspc { backend, .. } => Some(backend),
        }
    }
    pub fn request(&self) -> Option<u64> {
        match self.source {
            Source::Rspc { request, .. } => request,
            Source::Nobody => None,
        }
    }
    pub fn is_stopped(&self) -> bool {
        self.phase == Phase::Stopped
    }
    pub fn is_loading(&self) -> bool {
        self.phase.loading_since().is_some()
    }

    pub(super) fn startup_since(&self) -> Option<Instant> {
        self.phase.loading_since().filter(|_| !self.pause_requested)
    }

    pub(super) fn request_pause(&mut self, paused: bool) {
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

    pub(super) fn set_position(&mut self, position_ms: u64) {
        self.position_ms = position_ms;
        self.last_tick = Instant::now();
    }

    pub(super) fn release(&mut self, phase: Phase) {
        self.phase = phase;
        self.pause_requested = false;
        self.source = Source::Nobody;
    }

    pub(super) fn next_target(&self, index: usize) -> Option<PlayTarget> {
        if self.random && self.single == Mode::Off && !self.is_stopped() {
            self.pending_ids.first().copied().map(PlayTarget::Shuffled)
        } else if index + 1 < self.queue.entries.len() {
            Some(PlayTarget::Position(index + 1))
        } else if self.repeat && !self.queue.entries.is_empty() {
            Some(PlayTarget::Position(0))
        } else {
            None
        }
    }

    pub(in crate::daemon) fn unplayed(&self) -> impl Iterator<Item = &Entry> {
        let start = self.queue.cursor().map_or(0, |index| index + 1);
        let shuffle = self.shuffle.as_ref().filter(|_| self.random);
        let entries = self.queue.entries.iter().enumerate();
        entries.filter_map(move |(index, entry)| {
            match shuffle {
                Some(shuffle) => {
                    Some(entry.id) != self.queue.current && !shuffle.played.contains(&entry.id)
                }
                None => index >= start,
            }
            .then_some(entry)
        })
    }

    pub(super) fn previous_target(&mut self, index: usize) -> PlayTarget {
        let shuffled = self.random && !self.is_stopped();
        match &mut self.shuffle {
            Some(shuffle) if shuffled => shuffle
                .step_back()
                .map_or(PlayTarget::Position(index), PlayTarget::Id),
            _ => PlayTarget::Position(index.saturating_sub(1)),
        }
    }

    pub(crate) fn replacement(&self) -> Option<PlayTarget> {
        if let Some(id) = self.queue.current {
            return Some(PlayTarget::Id(id));
        }
        if self.random
            && let Some(shuffle) = &self.shuffle
        {
            return shuffle
                .pending()
                .iter()
                .copied()
                .find(|id| self.queue.index(*id).is_ok())
                .map(PlayTarget::Shuffled);
        }
        let first = self.queue.entries.first().filter(|_| self.repeat)?;
        Some(PlayTarget::Id(first.id))
    }

    pub(super) fn options(&self) -> Options {
        Options {
            repeat: self.repeat,
            random: self.random,
            single: self.single,
            volume: Some(self.volume),
        }
    }

    pub(super) fn leave_song(&mut self) -> Option<LeftSong> {
        let skipped = std::mem::take(&mut self.skipping);
        if std::mem::take(&mut self.song_left) || self.is_stopped() || self.is_loading() {
            return None;
        }
        let playback = self.playback();
        Some(LeftSong {
            track: playback.entry?.track,
            position_ms: playback.position_ms,
            skipped,
        })
    }

    pub(in crate::daemon) fn next_song_position(&self, index: usize) -> Option<usize> {
        if self.single != Mode::Off && !self.is_stopped() {
            return self.repeat.then_some(index);
        }
        self.next_target(index)?.index(&self.queue).ok()
    }

    pub fn playback(&self) -> Playback {
        let entry = self
            .queue
            .cursor()
            .and_then(|i| self.queue.entries.get(i).cloned());
        let position = self.position_ms.saturating_add(if self.phase.is_playing() {
            self.last_tick.elapsed().as_millis() as u64
        } else {
            0
        });
        Playback {
            position_ms: if self.is_stopped() {
                0
            } else {
                match entry.as_ref().map_or(0, |e| e.track.duration_ms) {
                    0 => position,
                    duration => position.min(duration),
                }
            },
            entry,
            playing: self.phase.is_playing(),
            stopped: self.is_stopped(),
            volume: self.volume,
            error: self.error.clone(),
        }
    }
}
