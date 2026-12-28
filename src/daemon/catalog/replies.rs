//! SQLite-backed Spotify reply cache with an in-memory LRU layer.
use super::{background, now};
use crate::{
    config::PlaylistExclusions,
    hash::sha256,
    paths::ensure_private_dir,
    spotify::reads::{Read, Resource},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::{HashMap, VecDeque},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;

const MAX_REPLIES: usize = 2048;
const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Replies with single songs to keep. Songs are also in `Catalog::tracks`,
/// so this only covers concurrent lookups.
const MAX_SONG_REPLIES: usize = 8;
const DB_FILE: &str = "catalog.db";

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub(super) struct Key {
    resource: Resource,
    offset: usize,
    version: u64,
    exclusions: Option<PlaylistExclusions>,
}
impl Key {
    fn db_key(&self) -> String {
        let text = serde_json::to_vec(self).expect("cache key is plain data");
        sha256(&text)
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

fn open_db(directory: &Path) -> Result<Connection> {
    ensure_private_dir(directory)?;
    let path = directory.join(DB_FILE);
    let conn = Connection::open(&path)?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS replies (
             key TEXT PRIMARY KEY,
             resource TEXT NOT NULL DEFAULT '',
             version INTEGER NOT NULL DEFAULT 0,
             fetched INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             payload BLOB NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_replies_updated ON replies(updated_at);
         CREATE TABLE IF NOT EXISTS versions (
             resource TEXT PRIMARY KEY,
             version INTEGER NOT NULL
         );",
    )?;
    // Migrate pre-resource databases cleanly without losing cached entries.
    let has_resource: bool = conn
        .prepare("PRAGMA table_info(replies)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .flatten()
        .any(|col| col == "resource");
    if !has_resource {
        conn.execute_batch(
            "ALTER TABLE replies ADD COLUMN resource TEXT NOT NULL DEFAULT '';
             ALTER TABLE replies ADD COLUMN version INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_replies_resource ON replies(resource, version);",
    )?;
    Ok(conn)
}

fn load_versions(conn: &Connection) -> HashMap<Resource, u64> {
    let Ok(mut stmt) = conn.prepare("SELECT resource, version FROM versions") else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    }) else {
        return HashMap::new();
    };
    rows.flatten()
        .filter_map(|(raw, ver)| {
            let resource: Resource = serde_json::from_str(&raw).ok()?;
            Some((resource, u64::try_from(ver).ok()?))
        })
        .collect()
}

pub(super) struct Replies {
    memory: Mutex<Memory>,
    /// Unset in demo mode. Updated when switching Spotify accounts live.
    directory: parking_lot::Mutex<Option<PathBuf>>,
    /// Serializes disk writes and cache clears.
    pub(super) writing: Mutex<()>,
    db: Arc<parking_lot::Mutex<Option<Connection>>>,
    versions: parking_lot::Mutex<HashMap<Resource, u64>>,
    expired_at: parking_lot::Mutex<HashMap<Resource, u64>>,
    generation: AtomicU64,
}
impl Replies {
    pub(super) fn new(directory: Option<PathBuf>) -> Self {
        let (conn, versions) = match directory.as_deref() {
            Some(dir) if dir.join(DB_FILE).is_file() => match open_db(dir) {
                Ok(conn) => {
                    let versions = load_versions(&conn);
                    (Some(conn), versions)
                }
                Err(_) => (None, HashMap::new()),
            },
            _ => (None, HashMap::new()),
        };
        Self {
            memory: Default::default(),
            directory: parking_lot::Mutex::new(directory),
            writing: Mutex::new(()),
            db: Arc::new(parking_lot::Mutex::new(conn)),
            versions: parking_lot::Mutex::new(versions),
            expired_at: Default::default(),
            generation: AtomicU64::new(0),
        }
    }
    pub(super) fn directory(&self) -> Option<PathBuf> {
        self.directory.lock().clone()
    }
    /// Point the cache at a new account directory (after live login/logout).
    pub(super) async fn switch_directory(&self, next: Option<PathBuf>) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.expired_at.lock().clear();
        *self.memory.lock().await = Memory::default();
        let _writing = self.writing.lock().await;
        *self.directory.lock() = next.clone();
        let db = Arc::clone(&self.db);
        let versions = tokio::task::spawn_blocking(move || {
            let mut guard = db.lock();
            *guard = None;
            match next.as_deref() {
                Some(dir) if dir.join(DB_FILE).is_file() => match open_db(dir) {
                    Ok(conn) => {
                        let versions = load_versions(&conn);
                        *guard = Some(conn);
                        versions
                    }
                    Err(_) => HashMap::new(),
                },
                _ => HashMap::new(),
            }
        })
        .await
        .unwrap_or_default();
        *self.versions.lock() = versions;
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
        let directory = self.directory()?;
        let db = Arc::clone(&self.db);
        let db_key = key.db_key();
        let row = tokio::task::spawn_blocking(move || -> Option<(u64, Vec<u8>)> {
            if !directory.join(DB_FILE).is_file() {
                return None;
            }
            let mut guard = db.lock();
            if guard.is_none() {
                *guard = open_db(&directory).ok();
            }
            let conn = guard.as_ref()?;
            let found = conn
                .query_row(
                    "SELECT fetched, updated_at, payload FROM replies WHERE key = ?1",
                    params![db_key],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Vec<u8>>(2)?,
                        ))
                    },
                )
                .optional()
                .ok()??;
            let now_ts = i64::try_from(now()).unwrap_or(i64::MAX);
            // Refresh LRU timestamp at most once per hour per entry.
            if now_ts.saturating_sub(found.1) >= 3600 {
                let _ = conn.execute(
                    "UPDATE replies SET updated_at = ?1 WHERE key = ?2",
                    params![now_ts, db_key],
                );
            }
            Some((u64::try_from(found.0).ok()?, found.2))
        })
        .await
        .ok()??;
        let value: Box<RawValue> = serde_json::from_slice(&row.1).ok()?;
        let mut reply = Reply {
            fetched: row.0,
            value,
        };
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
        if generation == self.generation() {
            memory.insert(key.clone(), Arc::clone(&reply));
        }
        Some(reply)
    }

    /// Store a reply for this generation. Returns `None` if invalidated while in flight.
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
        let Some(directory) = self.directory() else {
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
        let db = Arc::clone(&self.db);
        let db_key = key.db_key();
        let resource_json = serde_json::to_string(&key.resource).unwrap_or_default();
        let version = i64::try_from(key.version).unwrap_or(i64::MAX);
        let fetched = i64::try_from(reply.fetched).unwrap_or(i64::MAX);
        let updated = i64::try_from(now()).unwrap_or(i64::MAX);
        let payload = reply.value.get().as_bytes().to_vec();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut guard = db.lock();
            if guard.is_none() {
                *guard = Some(open_db(&directory)?);
            }
            let conn = guard.as_ref().expect("opened above");
            conn.execute(
                "INSERT OR REPLACE INTO replies (key, resource, version, fetched, updated_at, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![db_key, resource_json, version, fetched, updated, payload],
            )?;
            Ok(())
        })
        .await?
    }

    pub(super) fn outdate(&self, resource: &Resource) {
        *self.versions.lock().entry(resource.clone()).or_default() += 1;
    }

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
        let current_version = self.versions.lock().get(resource).copied().unwrap_or(0);
        if let Some(directory) = self.directory()
            && let Ok(resource_json) = serde_json::to_string(resource)
        {
            let db = Arc::clone(&self.db);
            let version = i64::try_from(current_version).unwrap_or(i64::MAX);
            tokio::task::spawn_blocking(move || -> Result<()> {
                if !directory.join(DB_FILE).is_file() {
                    return Ok(());
                }
                let mut guard = db.lock();
                if guard.is_none() {
                    *guard = Some(open_db(&directory)?);
                }
                if let Some(conn) = guard.as_ref() {
                    conn.execute(
                        "DELETE FROM replies WHERE resource = ?1 AND version < ?2",
                        params![resource_json, version],
                    )?;
                }
                Ok(())
            })
            .await??;
        }
        self.save_versions().await
    }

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
        let Some(directory) = self.directory() else {
            return;
        };
        let _writing = self.writing.lock().await;
        let db = Arc::clone(&self.db);
        let artwork = directory.join("artwork");
        let _ = tokio::fs::remove_dir_all(artwork).await;
        let result = tokio::task::spawn_blocking(move || -> Result<()> {
            if !directory.join(DB_FILE).is_file() {
                return Ok(());
            }
            let mut guard = db.lock();
            if guard.is_none() {
                *guard = Some(open_db(&directory)?);
            }
            if let Some(conn) = guard.as_ref() {
                conn.execute("DELETE FROM replies", [])?;
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;");
            }
            Ok(())
        })
        .await;
        if let Ok(Err(error)) = result {
            log::warn!("clearing the catalog cache: {error}");
        }
        if let Err(error) = self.save_versions().await {
            log::warn!("saving the catalog versions: {error:#}");
        }
    }

    /// Prune expired rows and enforce the total byte budget inside SQLite.
    pub(super) fn trim_db(&self, now_secs: u64, max_age_secs: u64, max_bytes: u64) -> Result<()> {
        let Some(directory) = self.directory() else {
            return Ok(());
        };
        if !directory.join(DB_FILE).is_file() {
            return Ok(());
        }
        let mut guard = self.db.lock();
        if guard.is_none() {
            *guard = Some(open_db(&directory)?);
        }
        let Some(conn) = guard.as_ref() else {
            return Ok(());
        };
        let cutoff = i64::try_from(now_secs.saturating_sub(max_age_secs)).unwrap_or(0);
        conn.execute("DELETE FROM replies WHERE updated_at < ?1", params![cutoff])?;
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(LENGTH(payload)), 0) FROM replies",
            [],
            |row| row.get(0),
        )?;
        let mut total = u64::try_from(total).unwrap_or(0);
        if total > max_bytes {
            let mut stmt =
                conn.prepare("SELECT key, LENGTH(payload) FROM replies ORDER BY updated_at ASC")?;
            let rows: Vec<(String, u64)> = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .flatten()
                .map(|(k, s)| (k, u64::try_from(s).unwrap_or(0)))
                .collect();
            drop(stmt);
            let tx = conn.unchecked_transaction()?;
            for (key, size) in rows {
                if total <= max_bytes {
                    break;
                }
                tx.execute("DELETE FROM replies WHERE key = ?1", params![key])?;
                total = total.saturating_sub(size);
            }
            tx.commit()?;
        }
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        Ok(())
    }

    async fn save_versions(&self) -> Result<()> {
        let Some(directory) = self.directory() else {
            return Ok(());
        };
        let snapshot: Vec<(String, i64)> = self
            .versions
            .lock()
            .iter()
            .filter_map(|(res, &ver)| {
                Some((serde_json::to_string(res).ok()?, i64::try_from(ver).ok()?))
            })
            .collect();
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut guard = db.lock();
            if guard.is_none() {
                *guard = Some(open_db(&directory)?);
            }
            let conn = guard.as_ref().expect("opened above");
            let tx = conn.unchecked_transaction()?;
            for (resource, version) in snapshot {
                tx.execute(
                    "INSERT OR REPLACE INTO versions (resource, version) VALUES (?1, ?2)",
                    params![resource, version],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    New,
    Same,
    Different,
}

pub(super) fn is_outdated(reply: &Reply, resource: &Resource) -> bool {
    reply.age() > background::max_age(resource)
}

#[cfg(test)]
impl Replies {
    pub(super) fn seed<R: Read>(&self, read: &R, exclusions: &PlaylistExclusions, reply: &Reply) {
        let directory = self.directory().unwrap();
        let mut guard = self.db.lock();
        if guard.is_none() {
            *guard = Some(open_db(&directory).unwrap());
        }
        let conn = guard.as_ref().unwrap();
        let key = self.key(read, exclusions).db_key();
        let fetched = i64::try_from(reply.fetched).unwrap_or(i64::MAX);
        conn.execute(
            "INSERT OR REPLACE INTO replies (key, fetched, updated_at, payload) VALUES (?1, ?2, ?3, ?4)",
            params![key, fetched, fetched, reply.value.get().as_bytes()],
        )
        .unwrap();
    }

    pub(super) fn has_persisted(&self, key: &Key) -> bool {
        let Some(directory) = self.directory() else {
            return false;
        };
        if !directory.join(DB_FILE).is_file() {
            return false;
        }
        let mut guard = self.db.lock();
        if guard.is_none() {
            *guard = open_db(&directory).ok();
        }
        let Some(conn) = guard.as_ref() else {
            return false;
        };
        conn.query_row(
            "SELECT 1 FROM replies WHERE key = ?1",
            params![key.db_key()],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    }

    pub(super) async fn forget_memory(&self) {
        *self.memory.lock().await = Memory::default();
        *self.db.lock() = None;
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
    fn oversized_reply_evicts_old_cache_entry() {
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
    fn sqlite_keys_stay_stable_and_trim_enforces_age_and_budget() {
        let dir = tempfile::tempdir().unwrap();
        let replies = Replies::new(Some(dir.path().to_path_buf()));
        let k = key(Resource::Songs(SongList::Playlist("mix".into())), 100);
        assert_eq!(
            k.db_key(),
            "237aab71e03ab948049a32a35b42900abefc92f7d87e9bd98a39d4ec47317d9b"
        );
        let conn = open_db(dir.path()).unwrap();
        for (id, age_days, payload) in [
            ("fresh", 0_u64, "aaaaaaaaaa"),
            ("mid", 5, "bbbbbbbbbb"),
            ("old", 31, "cccccccccc"),
        ] {
            let ts = now().saturating_sub(age_days * 86_400) as i64;
            conn.execute(
                "INSERT INTO replies (key, fetched, updated_at, payload) VALUES (?1, ?2, ?3, ?4)",
                params![id, ts, ts, payload.as_bytes()],
            )
            .unwrap();
        }
        drop(conn);
        replies.trim_db(now(), 30 * 86_400, 15).unwrap();
        let conn = open_db(dir.path()).unwrap();
        let keys: Vec<String> = conn
            .prepare("SELECT key FROM replies ORDER BY key")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(keys, ["fresh"]);
    }

    #[tokio::test]
    async fn sqlite_migrates_legacy_table_refreshes_lru_and_drops_outdated_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(DB_FILE);
        // Simulate a pre-migration database without `resource` / `version` columns.
        let k = key(Resource::Album("legacy".into()), 0);
        let stale_ts = now().saturating_sub(7200) as i64;
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE replies (
                     key TEXT PRIMARY KEY,
                     fetched INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL,
                     payload BLOB NOT NULL
                 );
                 CREATE TABLE versions (
                     resource TEXT PRIMARY KEY,
                     version INTEGER NOT NULL
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO replies (key, fetched, updated_at, payload) VALUES (?1, ?2, ?3, ?4)",
                params![k.db_key(), stale_ts, stale_ts, br#""legacy-ok""#.as_slice()],
            )
            .unwrap();
        }

        let replies = Arc::new(Replies::new(Some(dir.path().to_path_buf())));
        let hit = replies.get(&k).await.expect("migrated row readable");
        assert_eq!(hit.value::<String>().unwrap(), "legacy-ok");

        // Verify LRU `updated_at` was refreshed on hit (since it was >1 hour old).
        let updated: i64 = {
            let guard = replies.db.lock();
            guard
                .as_ref()
                .unwrap()
                .query_row(
                    "SELECT updated_at FROM replies WHERE key = ?1",
                    params![k.db_key()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(
            updated > stale_ts,
            "expected LRU touch: {updated} > {stale_ts}"
        );

        // Save a versioned entry, outdate it, and verify SQLite physically deletes the old row.
        let liked = Resource::Songs(SongList::Liked);
        let liked_key = key(liked.clone(), 0);
        replies.save(&liked_key, 0, reply("v0")).await.unwrap();
        assert!(replies.has_persisted(&liked_key));
        replies.outdate(&liked);
        replies.drop_outdated(&liked).await.unwrap();
        assert!(!replies.has_persisted(&liked_key));

        // Switch account directory and confirm complete isolation.
        let dir2 = tempfile::tempdir().unwrap();
        replies
            .switch_directory(Some(dir2.path().to_path_buf()))
            .await;
        assert!(replies.get(&k).await.is_none());
    }
}
