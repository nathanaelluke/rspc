//! Bounded in-memory LRU cache fronting the SQLite catalog reply store.
use super::{Key, Reply};
use crate::spotify::reads::Resource;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

pub(super) const MAX_REPLIES: usize = 2048;
pub(super) const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Replies with single songs to keep. Songs are also in `Catalog::tracks`,
/// so this only covers concurrent lookups.
pub(super) const MAX_SONG_REPLIES: usize = 8;

#[derive(Default)]
pub(super) struct Memory {
    pub(super) replies: HashMap<Key, (Arc<Reply>, u64)>,
    pub(super) songs: VecDeque<Key>,
    pub(super) bytes: usize,
    pub(super) clock: u64,
}

impl Memory {
    pub(super) fn insert(&mut self, key: Key, reply: Arc<Reply>) {
        self.remove(&key);
        if reply.size() > MAX_BYTES {
            return;
        }
        self.clock += 1;
        let used = self.clock;
        if matches!(key.resource, Resource::Tracks(_)) {
            self.songs.push_back(key.clone());
            if self.songs.len() > MAX_SONG_REPLIES
                && let Some(oldest) = self.songs.front().cloned()
            {
                self.remove(&oldest);
            }
        }
        if self.replies.len() >= MAX_REPLIES || self.bytes + reply.size() > MAX_BYTES {
            self.make_room(reply.size());
        }
        self.bytes += reply.size();
        self.replies.insert(key, (reply, used));
    }

    fn make_room(&mut self, needed: usize) {
        let target_bytes = (MAX_BYTES / 8 * 7).min(MAX_BYTES.saturating_sub(needed));
        let mut oldest: Vec<_> = self
            .replies
            .iter()
            .map(|(key, &(_, used))| (used, key.clone()))
            .collect();
        oldest.sort_unstable_by_key(|(used, _)| *used);
        for (_, key) in oldest {
            let few = self.replies.len() <= MAX_REPLIES / 8 * 7;
            if few && self.bytes <= target_bytes {
                break;
            }
            self.remove(&key);
        }
    }

    pub(super) fn remove(&mut self, key: &Key) {
        self.songs.retain(|song| song != key);
        if let Some((reply, _)) = self.replies.remove(key) {
            self.bytes -= reply.size();
        }
    }
}
