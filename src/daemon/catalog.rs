//! The user's music on Spotify and from MPD, as one library.
mod cover;
mod find;
mod folder;
mod gx;
mod library;
mod playlists;
mod releases;
mod requests;
mod store;
#[cfg(test)]
mod tests;
mod warm;

pub use folder::{Contents, Folder};
pub use gx::{GxLibrary, Played};
pub use playlists::PlaylistEdit;
pub(crate) use requests::for_gx;

use super::filter;
use crate::{
    config::{Settings, SettingsChanges},
    model::TrackInfo,
    spotify::{Account, is_signed_out, records::Album},
    text::form_encoded,
};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use requests::{Pace, is_background};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Weak},
};
use store::Store;

const MAX_KNOWN_SONGS: usize = 50_000;
const MAX_KNOWN_ALBUMS: usize = 10_000;

pub struct Catalog {
    pub settings: Mutex<Settings>,
    pub local: Arc<super::local::Library>,
    pub account: Account,
    store: Store,
    pace: Pace,
    /// Keep the same request from being sent twice at the same time.
    gates: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    refreshing: Mutex<HashSet<String>>,
    /// Every song seen so far, by URI.
    tracks: Mutex<HashMap<String, TrackInfo>>,
    /// By ID.
    albums: Mutex<HashMap<String, Album>>,
    /// The total plays of songs and when they were loaded, by URI.
    plays: Mutex<HashMap<String, (Option<u64>, std::time::Instant)>>,
    /// When the user added songs and albums, by URI.
    added: Mutex<HashMap<String, DateTime<Utc>>>,
    /// Counts changes that the interface has to show.
    pub changes: tokio::sync::watch::Sender<u64>,
    /// Why results are missing from replies that still succeeded.
    notice: Mutex<Option<String>>,
}

/// Where the cache of the account that is signed in belongs. Without a known one,
/// nothing is kept, so that nobody sees the library of someone else.
pub fn directory() -> Option<PathBuf> {
    let account = crate::spotify::login::credentials()?.username?;
    let name = format!("user-{}", form_encoded(&account));
    Some(crate::paths::cache().join("catalog-v4").join(name))
}

impl Catalog {
    /// `directory` keeps the replies between sessions.
    pub fn new(account: Account, directory: Option<PathBuf>) -> Self {
        Self {
            settings: Default::default(),
            local: Arc::new(super::local::Library::default()),
            account,
            store: Store::new(directory),
            pace: Default::default(),
            gates: Default::default(),
            refreshing: Default::default(),
            tracks: Default::default(),
            albums: Default::default(),
            plays: Default::default(),
            added: Default::default(),
            changes: Default::default(),
            notice: Default::default(),
        }
    }

    /// Explain why Spotify's part of a result is missing. People who never signed
    /// in see nothing.
    pub fn report_partial(&self, error: &anyhow::Error) {
        if is_background() || is_signed_out(error) {
            return;
        }
        log::warn!("showing local music only: {error:#}");
        let mut notice = self.notice.lock();
        notice.get_or_insert_with(|| format!("{error}; showing local music only"));
    }
    /// Leave out Spotify's part of a result if it failed and there is a local one.
    fn or_only_local<T: Default>(&self, spotify: Result<T>, is_local: bool) -> Result<T> {
        spotify.or_else(|error| {
            ensure!(is_local, error);
            self.report_partial(&error);
            Ok(T::default())
        })
    }
    pub fn notice(&self) -> Option<String> {
        self.notice.lock().clone()
    }

    /// Forget everything that was loaded.
    pub async fn invalidate(&self) {
        self.local.invalidate().await;
        self.store.clear();
        self.forget_songs();
    }
    fn forget_songs(&self) {
        self.tracks.lock().clear();
        self.albums.lock().clear();
        self.plays.lock().clear();
        self.added.lock().clear();
    }
    /// Remove old replies and covers from the disk.
    pub fn trim(&self) {
        if let Err(error) = self.store.trim() {
            log::debug!("trimming the cache: {error:#}");
        }
    }
    /// Use the cache of another account after a login or logout.
    pub fn reload_auth(&self) {
        *self.notice.lock() = None;
        self.store.switch(directory());
        self.forget_songs();
    }

    pub async fn reload_settings(&self) -> Result<SettingsChanges> {
        let (changes, mpd) = {
            let mut settings = self.settings.lock();
            (settings.refresh()?, settings.mpd.clone())
        };
        if changes.mpd && !self.account.is_demo() {
            self.local.configure(&mpd).await;
        }
        Ok(changes)
    }

    pub fn remember(&self, songs: Vec<TrackInfo>) -> Vec<TrackInfo> {
        let mut known = self.tracks.lock();
        for song in &songs {
            if let Some(uri) = &song.uri {
                known.insert(uri.clone(), song.clone());
            }
        }
        if known.len() > MAX_KNOWN_SONGS {
            let mut index = 0;
            known.retain(|_, _| {
                index += 1;
                index % 4 != 0
            });
        }
        drop(known);
        self.account.introduce(&songs);
        songs
    }
    pub fn known(&self, uri: &str) -> Option<TrackInfo> {
        self.tracks.lock().get(uri).cloned()
    }
    fn keep_albums(&self, albums: &[Album]) {
        let mut known = self.albums.lock();
        if known.len() > MAX_KNOWN_ALBUMS {
            known.clear();
        }
        known.extend(albums.iter().map(|album| (album.id.clone(), album.clone())));
    }
}

/// The name, with a number behind it if it is taken.
fn free_label(name: &str, is_taken: impl Fn(&str) -> bool) -> String {
    if !is_taken(name) {
        return name.to_owned();
    }
    let mut numbered = (2..).map(|number| format!("{name} ({number})"));
    numbered.find(|label| !is_taken(label)).expect("endless")
}
/// Add an entry, with its ID behind the name if that is taken. Unlike a number,
/// the ID stays the same when the order changes.
fn insert_named(items: &mut BTreeMap<String, String>, mut name: String, id: String) {
    if items.contains_key(&name) {
        name = format!("{name} [{id}]");
    }
    let label = free_label(&name, |label| items.contains_key(label));
    items.insert(label, id);
}
fn check_id(id: &str) -> Result<()> {
    let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric());
    ensure!(valid, "invalid Spotify ID");
    Ok(())
}
fn now() -> u64 {
    Utc::now().timestamp().max(0) as u64
}
