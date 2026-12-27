//! The user's music on Spotify and from MPD, as one library.
mod artist_albums;
mod artist_views;
mod artwork;
mod background;
mod bounded;
mod browse;
mod disk;
mod find;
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

pub use browse::PREFIX as CATALOG_PREFIX;
pub use gx::{GxLibrary, Played};
pub use playlists::SaveMode;

use self::{
    replies::Replies,
    requests::Pace,
    songs::Songs,
    views::{Gates, Views},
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
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;

pub struct Catalog {
    pub settings: parking_lot::Mutex<crate::config::Settings>,
    pub local: Arc<super::local::Library>,
    pub account: Account,
    replies: Arc<Replies>,
    pace: Pace,
    gates: Gates,
    views: Views,
    /// Every song seen so far.
    tracks: Mutex<Songs>,
    artwork: Mutex<artwork::Covers>,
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
            gates: Default::default(),
            views: Default::default(),
            tracks: Default::default(),
            artwork: Mutex::new(artwork::covers()),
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
    /// Load a resource again that was edited.
    async fn forget(&self, resource: &Resource) -> Result<()> {
        self.replies.outdate(resource);
        self.forget_view(resource).await;
        self.replies.drop_outdated(resource).await
    }
    /// Load a resource again after a failed edit, which Spotify may still have
    /// made. What is already loaded stays readable offline.
    async fn expire(&self, resource: &Resource) {
        self.replies.expire(resource).await;
        self.forget_view(resource).await;
    }
    async fn forget_view(&self, resource: &Resource) {
        match resource {
            Resource::Songs(list) => self.views.forget_songs(list).await,
            _ => {
                self.views.lists_version.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub async fn reload_settings(&self) -> Result<bool> {
        let changed = self.settings.lock().refresh()?;
        if changed {
            *self.warming.lock().await = Default::default();
            self.views.forget_playlists().await;
        }
        Ok(changed)
    }
    pub async fn remember(&self, tracks: Vec<TrackInfo>) -> Vec<TrackInfo> {
        self.tracks.lock().await.remember(&tracks);
        self.account.introduce(&tracks);
        tracks
    }
}

/// Add an entry, with its ID or a number behind the name if that is taken.
fn insert_named(items: &mut BTreeMap<String, String>, name: String, id: String) {
    let base = if items.contains_key(&name) {
        format!("{name} [{id}]")
    } else {
        name
    };
    let mut label = base.clone();
    let mut suffix = 2;
    while items.contains_key(&label) {
        label = format!("{base} ({suffix})");
        suffix += 1;
    }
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
