//! Spotify's replies, in memory and on disk. In memory they stay serialized,
//! because parsed ones take several times the space.
use super::{background, now};
use crate::{
    config::PlaylistExclusions,
    hash::sha256,
    paths::write_private_file_atomic,
    spotify::reads::{Read, Resource},
};
use anyhow::Result;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;

const MAX_REPLIES: usize = 2048;
const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Replies with single songs to keep. The songs are also in `Catalog::tracks`,
/// so this only has to cover requests made at the same time.
const MAX_SONG_REPLIES: usize = 8;
/// How often each resource was edited, which is part of the keys.
pub(super) const VERSIONS: &str = "versions.json";

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub(super) struct Key {
    resource: Resource,
    offset: usize,
    version: u64,
    /// These decide which playlists Spotify's list of playlists contains.
    exclusions: Option<PlaylistExclusions>,
}
impl Key {
    fn file_name(&self) -> String {
        let text = serde_json::to_vec(self).expect("a cache key is plain data");
        format!("{}.json", sha256(&text))
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Reply {
    pub(super) fetched: u64,
    value: Box<RawValue>,
}
impl Reply {
    pub(super) fn new(value: &impl Serialize) -> Result<Self> {
        Ok(Self {
            fetched: now(),
            value: to_raw_value(value)?,
        })
    }
    pub(super) fn value<T: DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_str(self.value.get())?)
    }
    pub(super) fn age(&self) -> u64 {
        now().saturating_sub(self.fetched)
    }
    /// The same reply, marked as outdated.
    fn expired(&self) -> Self {
        Self {
            fetched: 0,
            value: self.value.clone(),
        }
    }
    fn size(&self) -> usize {
        self.value.get().len()
    }
}

#[derive(Default)]
struct Memory {
    replies: HashMap<Key, (Arc<Reply>, u64)>,
    /// Keys of the replies with single songs, oldest first.
    songs: VecDeque<Key>,
    bytes: usize,
    clock: u64,
}
impl Memory {
    fn insert(&mut self, key: Key, reply: Arc<Reply>) {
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
    /// Drop several at once, so that a large library does not sort the replies
    /// for each new one.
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
    fn remove(&mut self, key: &Key) {
        self.songs.retain(|song| song != key);
        if let Some((reply, _)) = self.replies.remove(key) {
            self.bytes -= reply.size();
        }
    }
}

pub(super) struct Replies {
    memory: Mutex<Memory>,
    /// The demo has no files.
    directory: Option<PathBuf>,
    /// Held while files change.
    pub(super) writing: Mutex<()>,
    versions: parking_lot::Mutex<HashMap<Resource, u64>>,
    /// Timestamp at which each resource was marked expired after a failed edit,
    /// so replies loaded back from disk are treated as outdated too.
    expired_at: parking_lot::Mutex<HashMap<Resource, u64>>,
    /// How often everything was dropped.
    generation: AtomicU64,
}
impl Replies {
    pub(super) fn new(directory: Option<PathBuf>) -> Self {
        let versions: Vec<(Resource, u64)> = directory
            .as_ref()
            .and_then(|directory| std::fs::read(directory.join(VERSIONS)).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            memory: Default::default(),
            directory,
            writing: Mutex::new(()),
            versions: parking_lot::Mutex::new(versions.into_iter().collect()),
            expired_at: Default::default(),
            generation: AtomicU64::new(0),
        }
    }
    pub(super) fn directory(&self) -> Option<&PathBuf> {
        self.directory.as_ref()
    }
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }
    pub(super) fn key(&self, read: &impl Read, exclusions: &PlaylistExclusions) -> Key {
        let resource = read.resource();
        Key {
            version: self.versions.lock().get(&resource).copied().unwrap_or(0),
            exclusions: (resource == Resource::Playlists).then(|| exclusions.clone()),
            offset: read.offset(),
            resource,
        }
    }

    pub(super) async fn in_memory(&self, key: &Key) -> Option<Arc<Reply>> {
        self.memory
            .lock()
            .await
            .replies
            .get(key)
            .map(|(reply, _)| Arc::clone(reply))
    }
    pub(super) async fn get(&self, key: &Key) -> Option<Arc<Reply>> {
        let generation = self.generation();
        {
            let mut memory = self.memory.lock().await;
            let next_clock = memory.clock + 1;
            if let Some((reply, used)) = memory.replies.get_mut(key) {
                let reply = Arc::clone(reply);
                *used = next_clock;
                memory.clock = next_clock;
                return Some(reply);
            }
        }
        let file = self.directory.as_ref()?.join(key.file_name());
        let bytes = tokio::fs::read(file).await.ok()?;
        let mut reply: Reply = serde_json::from_slice(&bytes).ok()?;
        if self
            .expired_at
            .lock()
            .get(&key.resource)
            .is_some_and(|&at| reply.fetched <= at)
        {
            reply.fetched = 0;
        }
        let reply = Arc::new(reply);
        let mut memory = self.memory.lock().await;
        // Everything may have been dropped while this file was read.
        if generation == self.generation() {
            memory.insert(key.clone(), Arc::clone(&reply));
        }
        Some(reply)
    }
    /// Keep a reply that was requested in this generation. Returns whether it is
    /// different from the last one, or `None` if it came too late.
    pub(super) async fn insert(
        self: &Arc<Self>,
        generation: u64,
        key: &Key,
        reply: Arc<Reply>,
    ) -> Option<Change> {
        let mut memory = self.memory.lock().await;
        if generation != self.generation() {
            return None;
        }
        let change = match memory.replies.get(key) {
            None => Change::New,
            // Equal values are always serialized the same way.
            Some((old, _)) if old.value.get() == reply.value.get() => Change::Same,
            Some(_) => Change::Different,
        };
        memory.insert(key.clone(), Arc::clone(&reply));
        self.expired_at.lock().remove(&key.resource);
        drop(memory);
        let replies = Arc::clone(self);
        let key = key.clone();
        tokio::spawn(async move {
            if let Err(error) = replies.save(&key, generation, reply).await {
                log::debug!("could not save a Spotify reply: {error}");
            }
        });
        Some(change)
    }
    pub(super) async fn save(&self, key: &Key, generation: u64, reply: Arc<Reply>) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        let _writing = self.writing.lock().await;
        if generation != self.generation()
            || self
                .versions
                .lock()
                .get(&key.resource)
                .copied()
                .unwrap_or(0)
                != key.version
        {
            return Ok(());
        }
        let file = directory.join(key.file_name());
        tokio::task::spawn_blocking(move || {
            write_private_file_atomic(&file, &serde_json::to_vec(reply.as_ref())?)
        })
        .await?
    }

    /// Never use the present replies about this resource again.
    pub(super) fn outdate(&self, resource: &Resource) {
        *self.versions.lock().entry(resource.clone()).or_default() += 1;
    }
    /// Remember that a resource is outdated after a restart, and free its memory.
    pub(super) async fn drop_outdated(&self, resource: &Resource) -> Result<()> {
        let mut memory = self.memory.lock().await;
        let outdated = memory
            .replies
            .keys()
            .filter(|key| key.resource == *resource);
        for key in outdated.cloned().collect::<Vec<_>>() {
            memory.remove(&key);
        }
        drop(memory);
        let _writing = self.writing.lock().await;
        self.save_versions().await
    }
    /// Request the replies about a resource again, but keep the old ones until
    /// then.
    pub(super) async fn expire(&self, resource: &Resource) {
        self.expired_at.lock().insert(resource.clone(), now());
        for (key, (reply, _)) in &mut self.memory.lock().await.replies {
            if key.resource == *resource {
                *reply = Arc::new(reply.expired());
            }
        }
    }
    pub(super) async fn clear(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.expired_at.lock().clear();
        *self.memory.lock().await = Memory::default();
        let Some(directory) = &self.directory else {
            return;
        };
        let _writing = self.writing.lock().await;
        match tokio::fs::remove_dir_all(directory).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                log::warn!("clearing the catalog cache: {error}");
            }
            _ => {}
        }
        // If the versions started again from zero, old files could match.
        if let Err(error) = self.save_versions().await {
            log::warn!("saving the catalog versions: {error:#}");
        }
    }
    /// Callers hold `writing`, so that older versions never replace newer ones.
    async fn save_versions(&self) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&self.versions.lock().iter().collect::<Vec<_>>())?;
        let file = directory.join(VERSIONS);
        tokio::task::spawn_blocking(move || write_private_file_atomic(&file, &bytes)).await?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    New,
    Same,
    Different,
}

/// Whether a reply has to be requested again before it is used once more.
pub(super) fn is_outdated(reply: &Reply, resource: &Resource) -> bool {
    reply.age() > background::max_age(resource)
}

#[cfg(test)]
impl Replies {
    /// Put a reply where an earlier session would have left it.
    pub(super) fn seed<R: Read>(&self, read: &R, exclusions: &PlaylistExclusions, reply: &Reply) {
        let file = self
            .directory
            .as_ref()
            .unwrap()
            .join(self.key(read, exclusions).file_name());
        write_private_file_atomic(&file, &serde_json::to_vec(reply).unwrap()).unwrap();
    }
    pub(super) fn file(&self, key: &Key) -> PathBuf {
        self.directory.as_ref().unwrap().join(key.file_name())
    }
    pub(super) async fn forget_memory(&self) {
        *self.memory.lock().await = Memory::default();
    }
    pub(super) fn version(&self, resource: &Resource) -> u64 {
        self.versions.lock().get(resource).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spotify::reads::SongList;

    fn key(resource: Resource, offset: usize) -> Key {
        Key {
            resource,
            offset,
            version: 0,
            exclusions: None,
        }
    }
    fn album(index: usize) -> Key {
        key(Resource::Album(index.to_string()), 0)
    }
    fn songs(index: usize) -> Key {
        key(Resource::Tracks(vec![index.to_string()]), 0)
    }
    fn reply(value: impl Serialize) -> Arc<Reply> {
        Arc::new(Reply::new(&value).unwrap())
    }
    fn assert_consistent(memory: &Memory) {
        let bytes: usize = memory.replies.values().map(|(reply, _)| reply.size()).sum();
        assert_eq!(memory.bytes, bytes);
        assert!(memory.bytes <= MAX_BYTES);
        assert!(memory.replies.len() <= MAX_REPLIES);
        assert!(memory.songs.len() <= MAX_SONG_REPLIES);
        assert!(
            memory
                .songs
                .iter()
                .all(|key| memory.replies.contains_key(key))
        );
    }

    #[test]
    fn a_full_cache_keeps_the_recently_used_replies() {
        let mut memory = Memory::default();
        for index in 0..MAX_REPLIES {
            memory.insert(album(index), reply(index));
        }
        let used = Arc::clone(&memory.replies[&album(0)].0);
        memory.insert(album(0), used);
        memory.insert(album(MAX_REPLIES), reply("new"));
        assert!(memory.replies.len() > MAX_REPLIES / 2);
        assert!(memory.replies.contains_key(&album(0)));
        assert!(memory.replies.contains_key(&album(MAX_REPLIES)));
        assert!(!memory.replies.contains_key(&album(1)));
        assert_consistent(&memory);
    }

    #[test]
    fn large_replies_count_by_size() {
        let mut memory = Memory::default();
        let text = "x".repeat(MAX_BYTES / 20);
        for index in 0..100 {
            memory.insert(album(index), reply(&text));
            assert_consistent(&memory);
        }
        assert!(memory.replies.len() >= 16);
        assert!(memory.replies.contains_key(&album(99)));
        assert!(!memory.replies.contains_key(&album(0)));
    }

    #[test]
    fn a_reply_that_is_too_large_only_removes_the_old_one() {
        let mut memory = Memory::default();
        memory.insert(songs(0), reply("old"));
        memory.insert(songs(1), reply("other"));
        memory.insert(songs(0), reply("x".repeat(MAX_BYTES)));
        assert!(!memory.replies.contains_key(&songs(0)));
        assert!(memory.replies.contains_key(&songs(1)));
        assert_consistent(&memory);
    }

    #[test]
    fn single_songs_do_not_displace_other_replies() {
        let mut memory = Memory::default();
        let liked = key(Resource::Songs(SongList::Liked), 0);
        memory.insert(liked.clone(), reply("liked"));
        for index in 0..MAX_REPLIES * 2 {
            memory.insert(songs(index), reply(index));
        }
        assert_eq!(memory.replies.len(), MAX_SONG_REPLIES + 1);
        assert!(memory.replies.contains_key(&liked));
        // Reading one again keeps it, without counting it twice.
        let first = memory.songs[0].clone();
        let entry = Arc::clone(&memory.replies[&first].0);
        memory.insert(first.clone(), entry);
        memory.insert(songs(MAX_REPLIES * 3), reply("new"));
        assert!(memory.replies.contains_key(&first));
        assert_consistent(&memory);
    }

    #[tokio::test]
    async fn forgetting_a_resource_leaves_the_others() {
        let replies = Arc::new(Replies::new(None));
        let liked = Resource::Songs(SongList::Liked);
        let keys = [key(liked.clone(), 0), key(liked.clone(), 100), album(0)];
        for key in &keys {
            replies.insert(0, key, reply("songs")).await;
        }
        replies.outdate(&liked);
        replies.drop_outdated(&liked).await.unwrap();
        assert!(replies.get(&keys[0]).await.is_none());
        assert!(replies.get(&keys[1]).await.is_none());
        assert!(replies.get(&keys[2]).await.is_some());
        assert_consistent(&*replies.memory.lock().await);
    }

    #[test]
    fn saved_replies_are_read_back_exactly() {
        let value = vec![Some(("ü\n".to_owned(), 1.5)), None];
        let saved = serde_json::to_vec(&Reply::new(&value).unwrap()).unwrap();
        let read: Reply = serde_json::from_slice(&saved).unwrap();
        assert_eq!(read.value::<Vec<Option<(String, f64)>>>().unwrap(), value);
        assert!(read.age() < 60);
    }

    #[test]
    fn file_names_stay_the_same_between_versions_of_rspc() {
        let key = key(Resource::Songs(SongList::Playlist("mix".into())), 100);
        let name = "237aab71e03ab948049a32a35b42900abefc92f7d87e9bd98a39d4ec47317d9b.json";
        assert_eq!(key.file_name(), name);
    }
}
