//! The order of a shuffled queue.
use crate::daemon::{options::Mode, queue::Queue};
use rand::seq::SliceRandom;
use std::collections::{HashSet, VecDeque};

/// Every song plays once before any plays again.
#[derive(Default)]
pub struct Shuffle {
    pub played: HashSet<u32>,
    remaining: Vec<u32>,
    /// The songs after those, if the queue repeats.
    next_cycle: Vec<u32>,
    /// What has played, ending with the current song.
    history: VecDeque<u32>,
}

const MAX_HISTORY: usize = 1000;

/// Add those of the IDs that are missing, in any order.
fn add_missing(list: &mut Vec<u32>, ids: impl Iterator<Item = u32>) {
    let known: HashSet<_> = list.iter().copied().collect();
    let mut added: Vec<_> = ids.filter(|id| !known.contains(id)).collect();
    added.shuffle(&mut rand::rng());
    list.extend(added);
}

impl Shuffle {
    /// Follow the queue.
    pub fn sync(&mut self, queue: &Queue, repeat: bool) {
        let ids: HashSet<_> = queue.entries.iter().map(|entry| entry.id).collect();
        self.played.extend(queue.current);
        self.played.retain(|id| ids.contains(id));
        self.history.retain(|id| ids.contains(id));
        self.remaining
            .retain(|id| ids.contains(id) && !self.played.contains(id));
        let unplayed = ids.iter().filter(|id| !self.played.contains(id));
        add_missing(&mut self.remaining, unplayed.copied());
        if queue.current.is_some() && self.history.back() != queue.current.as_ref() {
            self.history.extend(queue.current);
            if self.history.len() > MAX_HISTORY {
                self.history.pop_front();
            }
        }
        if repeat && self.remaining.is_empty() {
            let stays = |id: &u32| queue.consume == Mode::Off || Some(*id) != queue.current;
            self.next_cycle.retain(|id| ids.contains(id) && stays(id));
            add_missing(&mut self.next_cycle, ids.into_iter().filter(stays));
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
    /// Go back to the song before the current one, which plays again after it.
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
