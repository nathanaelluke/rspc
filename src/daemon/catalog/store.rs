//! Spotify's replies, kept in SQLite between sessions.
use super::now;
use crate::{
    config::PlaylistExclusions,
    paths::ensure_private_dir,
    spotify::reads::{Read, Resource},
};
use anyhow::Result;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::path::{Path, PathBuf};

const FILE: &str = "replies.db";
const MAX_AGE: u64 = 30 * 24 * 60 * 60;
const MAX_BYTES: u64 = 256 * 1024 * 1024;

pub(super) struct Key {
    pub(super) text: String,
    resource: String,
}
impl Key {
    pub(super) fn new(read: &impl Read, rules: &PlaylistExclusions) -> Self {
        let resource = read.resource();
        let rules = (resource == Resource::Playlists).then_some(rules);
        let text = json(&(&resource, read.offset(), rules));
        let resource = json(&resource);
        Self { text, resource }
    }
}
fn json(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("this is plain data")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    New,
    Same,
    Different,
}

pub(super) struct Store(Mutex<State>);
struct State {
    db: Connection,
    directory: Option<PathBuf>,
    /// Counts edits. A reply from before one is not kept.
    generation: u64,
}

fn open(directory: Option<&Path>) -> Result<Connection> {
    let db = match directory {
        Some(directory) => {
            ensure_private_dir(directory)?;
            Connection::open(directory.join(FILE))?
        }
        None => Connection::open_in_memory()?,
    };
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS replies (
             key TEXT PRIMARY KEY,
             resource TEXT NOT NULL,
             fetched INTEGER NOT NULL,
             used INTEGER NOT NULL,
             reply TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS by_resource ON replies(resource);",
    )?;
    Ok(db)
}
/// A broken cache is made anew, and rspc works without one.
fn open_or_rebuild(directory: Option<&Path>) -> Connection {
    let rebuild = |error| {
        log::warn!("the Spotify cache is made anew: {error:#}");
        if let Some(directory) = directory {
            for end in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(directory.join(format!("{FILE}{end}")));
            }
        }
        open(directory)
    };
    let db = open(directory).or_else(rebuild).or_else(|_| open(None));
    db.expect("a database in memory needs no files")
}

impl Store {
    pub(super) fn new(directory: Option<PathBuf>) -> Self {
        Self(Mutex::new(State {
            db: open_or_rebuild(directory.as_deref()),
            directory,
            generation: 0,
        }))
    }
    pub(super) fn switch(&self, directory: Option<PathBuf>) {
        let mut state = self.0.lock();
        state.db = open_or_rebuild(directory.as_deref());
        state.directory = directory;
        state.generation += 1;
    }
    pub(super) fn directory(&self) -> Option<PathBuf> {
        self.0.lock().directory.clone()
    }
    pub(super) fn generation(&self) -> u64 {
        self.0.lock().generation
    }

    /// The reply and its age in seconds.
    pub(super) fn get<R: Read>(&self, key: &Key) -> Option<(R::Reply, u64)> {
        let (reply, fetched) = {
            let db = &self.0.lock().db;
            let mut found = db
                .prepare_cached("SELECT reply, fetched, used FROM replies WHERE key = ?1")
                .ok()?;
            let row = found.query_row([&key.text], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            });
            let (reply, fetched, used): (String, u64, u64) = row.optional().ok()??;
            if now().saturating_sub(used) > 3600 {
                let update = "UPDATE replies SET used = ?1 WHERE key = ?2";
                let _ = db.execute(update, params![now(), key.text]);
            }
            (reply, fetched)
        };
        let reply = serde_json::from_str(&reply).ok()?;
        Some((reply, now().saturating_sub(fetched)))
    }
    pub(super) fn insert(&self, generation: u64, key: &Key, value: &impl Serialize) -> Change {
        self.insert_at(now(), generation, key, value)
    }
    pub(super) fn insert_at(
        &self,
        fetched: u64,
        generation: u64,
        key: &Key,
        value: &impl Serialize,
    ) -> Change {
        let reply = json(value);
        let state = self.0.lock();
        if generation != state.generation {
            return Change::Same;
        }
        let old = "SELECT reply = ?1 FROM replies WHERE key = ?2";
        let same = state
            .db
            .query_row(old, params![reply, key.text], |row| row.get(0));
        let insert = "INSERT OR REPLACE INTO replies VALUES (?1, ?2, ?3, ?3, ?4)";
        let values = params![key.text, key.resource, fetched, reply];
        if let Err(error) = state.db.execute(insert, values) {
            log::debug!("could not keep a reply from Spotify: {error}");
        }
        match same {
            Ok(true) => Change::Same,
            Ok(false) => Change::Different,
            Err(_) => Change::New,
        }
    }

    fn change(&self, sql: &str, values: impl rusqlite::Params) {
        let mut state = self.0.lock();
        state.generation += 1;
        if let Err(error) = state.db.execute(sql, values) {
            log::warn!("the Spotify cache could not be changed: {error}");
        }
    }
    /// Load a resource again that was edited.
    pub(super) fn forget(&self, resource: &Resource) {
        self.change("DELETE FROM replies WHERE resource = ?1", [json(resource)]);
    }
    /// Load a resource again after a failed edit, which Spotify may still have
    /// made. What is already loaded stays readable offline.
    pub(super) fn expire(&self, resource: &Resource) {
        let expire = "UPDATE replies SET fetched = 0 WHERE resource = ?1";
        self.change(expire, [json(resource)]);
    }
    pub(super) fn clear(&self) {
        self.change("DELETE FROM replies", []);
        if let Some(directory) = self.directory() {
            let _ = std::fs::remove_dir_all(directory.join("covers"));
        }
    }

    /// Remove what was not used for a long time, and the caches of other accounts
    /// and versions.
    pub(super) fn trim(&self) -> Result<()> {
        self.trim_replies(now(), MAX_BYTES)?;
        let Some(directory) = self.directory() else {
            return Ok(());
        };
        super::cover::trim(&directory.join("covers"))?;
        let accounts = directory.parent().unwrap_or(&directory);
        for other in std::fs::read_dir(accounts)? {
            let other = other?.path();
            let age = other.join(FILE).metadata()?.modified()?.elapsed();
            if other != directory && age.is_ok_and(|age| age.as_secs() > MAX_AGE) {
                std::fs::remove_dir_all(other)?;
            }
        }
        for old in ["catalog-v2", "catalog-v3"] {
            let _ = std::fs::remove_dir_all(accounts.with_file_name(old));
        }
        Ok(())
    }
    fn trim_replies(&self, now: u64, max_bytes: u64) -> Result<()> {
        let db = &self.0.lock().db;
        db.execute(
            "DELETE FROM replies WHERE used < ?1",
            [now.saturating_sub(MAX_AGE)],
        )?;
        db.execute(
            "DELETE FROM replies WHERE key IN (SELECT key FROM (
                 SELECT key, SUM(LENGTH(reply)) OVER (ORDER BY used DESC, key) AS total
                 FROM replies
             ) WHERE total > ?1)",
            [max_bytes],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spotify::reads::AlbumById;

    fn key(id: &str) -> Key {
        Key::new(&AlbumById(id.into()), &PlaylistExclusions::default())
    }
    fn has(store: &Store, id: &str) -> bool {
        let find = "SELECT 1 FROM replies WHERE key = ?1";
        let found = store
            .0
            .lock()
            .db
            .query_row(find, [key(id).text], |_| Ok(()));
        found.is_ok()
    }

    #[test]
    fn old_and_excess_replies_are_removed() {
        let store = Store::new(None);
        for (id, days) in [("fresh", 0), ("older", 5), ("old", 31)] {
            store.insert_at(now() - days * 86_400, 0, &key(id), &"0123456789");
        }
        store.trim_replies(now(), 24).unwrap();
        assert!(has(&store, "fresh") && has(&store, "older") && !has(&store, "old"));
        store.trim_replies(now(), 12).unwrap();
        assert!(has(&store, "fresh") && !has(&store, "older"));
    }

    #[test]
    fn a_reply_from_before_an_edit_is_not_kept() {
        let store = Store::new(None);
        let generation = store.generation();
        assert_eq!(store.insert(generation, &key("a"), &1), Change::New);
        assert_eq!(store.insert(generation, &key("a"), &1), Change::Same);
        assert_eq!(store.insert(generation, &key("a"), &2), Change::Different);
        store.forget(&Resource::Album("a".into()));
        store.insert(generation, &key("a"), &1);
        assert!(!has(&store, "a"));
    }

    #[test]
    fn a_broken_cache_is_made_anew() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().join("user");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(
            directory.join(FILE),
            "not a database, but long enough for one",
        )
        .unwrap();
        let store = Store::new(Some(directory.clone()));
        store.insert(0, &key("a"), &1);
        drop(store);
        assert!(has(&Store::new(Some(directory)), "a"));
    }
}
