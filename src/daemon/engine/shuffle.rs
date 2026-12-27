//! The order of the songs in random mode.
use crate::daemon::{options::Mode, queue::Queue};
use std::collections::{HashSet, VecDeque};

#[derive(Default)]
pub struct Shuffle {
    pub played: HashSet<u32>,
    pub remaining: Vec<u32>,
    pub next_cycle: Vec<u32>,
    /// Tracks in the order they played, ending with the current one.
    pub history: VecDeque<u32>,
    pub queue_version: Option<u32>,
}
const MAX_SHUFFLE_HISTORY: usize = 1000;
impl Shuffle {
    pub fn sync(&mut self, queue: &Queue, repeat: bool) {
        use rand::seq::SliceRandom;

        if self.queue_version != Some(queue.version) {
            let live: HashSet<_> = queue.entries.iter().map(|entry| entry.id).collect();
            self.played.retain(|id| live.contains(id));
            self.history.retain(|id| live.contains(id));
            self.played.extend(queue.current);
            self.remaining
                .retain(|id| live.contains(id) && !self.played.contains(id));
            let known: HashSet<_> = self.played.iter().chain(&self.remaining).copied().collect();
            let mut added: Vec<_> = queue
                .entries
                .iter()
                .map(|entry| entry.id)
                .filter(|id| !known.contains(id))
                .collect();
            added.shuffle(&mut rand::rng());
            self.remaining.extend(added);
            self.queue_version = Some(queue.version);
        } else if let Some(id) = queue.current
            && self.played.insert(id)
        {
            if self.remaining.first() == Some(&id) {
                self.remaining.remove(0);
            } else {
                self.remaining.retain(|candidate| *candidate != id);
            }
        }
        if let Some(id) = queue.current
            && self.history.back() != Some(&id)
        {
            self.history.push_back(id);
            if self.history.len() > MAX_SHUFFLE_HISTORY {
                self.history.pop_front();
            }
        }
        if repeat && self.remaining.is_empty() {
            let live: HashSet<_> = queue.entries.iter().map(|entry| entry.id).collect();
            let eligible = |id: &u32| {
                live.contains(id) && (queue.consume == Mode::Off || Some(*id) != queue.current)
            };
            self.next_cycle.retain(eligible);
            let scheduled: HashSet<_> = self.next_cycle.iter().copied().collect();
            let mut added: Vec<_> = queue
                .entries
                .iter()
                .map(|entry| entry.id)
                .filter(|id| eligible(id) && !scheduled.contains(id))
                .collect();
            added.shuffle(&mut rand::rng());
            self.next_cycle.extend(added);
        } else {
            self.next_cycle.clear();
        }
    }
    pub fn pending(&self) -> &[u32] {
        if self.remaining.is_empty() {
            &self.next_cycle
        } else {
            &self.remaining
        }
    }
    /// Go back to the track that played before the current one, which becomes
    /// the next one again. Returns nothing at the start of the history.
    pub fn step_back(&mut self) -> Option<u32> {
        let previous = *self.history.iter().nth_back(1)?;
        let current = self.history.pop_back()?;
        self.played.remove(&current);
        self.remaining.retain(|id| *id != current);
        self.remaining.insert(0, current);
        Some(previous)
    }
    pub fn advance_cycle(&mut self) {
        if self.remaining.is_empty() {
            self.played.clear();
            self.remaining = std::mem::take(&mut self.next_cycle);
        }
    }
}
