//! The user's music on Spotify and from MPD, as one library.
mod artist_albums;
mod artist_views;
mod artwork;
mod background;
mod bounded;
mod browse;
mod cache;
mod disk;
mod find;
mod folder;
mod gx;
mod library;
mod people;
mod playlists;
mod replies;
mod requests;
mod resolve;
mod selection;
mod song_lists;
mod songs;
#[cfg(test)]
mod tests;
mod views;

pub(crate) use background::run_unbounded as in_background;
pub use folder::{Contents, Folder};
pub use gx::{GxLibrary, Played};
pub use playlists::{PlaylistEdit, PlaylistRange, SaveMode};
pub use selection::SelectionKind;

use self::{
    cache::{Cache, Gates},
    replies::{Key, Replies},
    requests::Pace,
    songs::Songs,
    views::Views,
};
use super::filter;
use crate::{
    model::TrackInfo,
    spotify::{Account, reads::Resource},
};
use anyhow::{Result, ensure};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
};
use tokio::sync::Mutex;

pub struct Catalog {
    pub settings: parking_lot::Mutex<crate::config::Settings>,
    pub local: Arc<super::local::Library>,
    pub account: Account,
    replies: Arc<Replies>,
    pace: Pace,
    /// For requests that are on their way.
    requests: Gates<Key>,
    views: Views,
    /// Every song seen so far.
    tracks: Mutex<Songs>,
    covers: Cache<String, Arc<Vec<u8>>>,
    warming: Mutex<background::WarmPlan>,
    /// Counts changes that the interface has to show.
    content_revision: AtomicU64,
    /// Why results are missing from replies that still succeeded.
    notice: parking_lot::Mutex<Option<String>>,
}

/// Where the cache for the account that is signed in belongs.
pub fn directory() -> PathBuf {
    let account = crate::spotify::login::cached_account();
    crate::paths::cache()
        .join("catalog-v3")
        .join(account_directory(account.as_deref()))
}
fn account_directory(account: Option<&str>) -> String {
    match account {
        Some(account) => crate::hash::sha256(account.as_bytes()),
        // Never show one account's library to another.
        None => uuid::Uuid::new_v4().to_string(),
    }
}

impl Catalog {
    /// `directory` keeps the replies between sessions.
    pub fn new(account: Account, directory: Option<PathBuf>) -> Self {
        Self {
            settings: Default::default(),
            local: Arc::new(super::local::Library::new()),
            account,
            replies: Arc::new(Replies::new(directory)),
            pace: Default::default(),
            requests: Default::default(),
            views: Default::default(),
            tracks: Default::default(),
            covers: artwork::memory_cache(),
            warming: Default::default(),
            content_revision: AtomicU64::new(0),
            notice: Default::default(),
        }
    }

    /// Explain why Spotify's part of a result is missing. People who never signed
    /// in see nothing.
    pub fn report_partial(&self, error: &anyhow::Error) {
        if background::is_background() || crate::spotify::connection::is_signed_out(error) {
            return;
        }
        log::warn!("showing local music only: {error:#}");
        self.notice
            .lock()
            .get_or_insert_with(|| format!("{error}; showing local music only"));
    }
    pub fn notice(&self) -> Option<String> {
        self.notice.lock().clone()
    }
    pub fn clear_notice(&self) {
        *self.notice.lock() = None;
    }

    /// Forget everything that was loaded.
    pub async fn invalidate(self: &Arc<Self>) {
        self.local.invalidate().await;
        self.replies.clear().await;
        self.views.clear().await;
        self.tracks.lock().await.clear();
        *self.warming.lock().await = Default::default();
    }

    /// Switch the on-disk cache directory and clear in-memory views after login/logout.
    pub async fn reload_auth(&self, next_directory: Option<PathBuf>) {
        self.clear_notice();
        self.replies.switch_directory(next_directory).await;
        self.views.clear().await;
        self.tracks.lock().await.clear();
        *self.warming.lock().await = Default::default();
    }
    /// Load a resource again that was edited.
    async fn forget(&self, resource: &Resource) -> Result<()> {
        self.replies.outdate(resource);
        self.views.forget(resource).await;
        self.replies.drop_outdated(resource).await
    }
    /// Load a resource again after a failed edit, which Spotify may still have
    /// made. What is already loaded stays readable offline.
    async fn expire(&self, resource: &Resource) {
        self.replies.expire(resource).await;
        self.views.forget(resource).await;
    }

    pub async fn reload_settings(&self) -> Result<crate::config::SettingsChanges> {
        let (changes, mpd, path) = {
            let mut settings = self.settings.lock();
            let changes = settings.refresh()?;
            (
                changes,
                settings.mpd.clone(),
                settings.path().map(std::path::Path::to_path_buf),
            )
        };
        if changes.mpd && !self.account.is_demo() && self.local.configure(&mpd, path.as_deref()) {
            self.local.reset_connection().await;
        }
        if changes.rules {
            *self.warming.lock().await = Default::default();
            self.views.forget_playlists().await;
        }
        Ok(changes)
    }
    pub async fn remember(&self, tracks: Vec<TrackInfo>) -> Vec<TrackInfo> {
        self.tracks.lock().await.remember(&tracks);
        self.account.introduce(&tracks);
        tracks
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
/// A name as one part of a path that the interface shows.
fn path_label(name: &str) -> String {
    name.replace(['\n', '\r', '\0'], " ").replace('/', "∕")
}
fn check_id(id: &str) -> Result<()> {
    let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric());
    ensure!(valid, "invalid Spotify ID");
    Ok(())
}
fn now() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}
