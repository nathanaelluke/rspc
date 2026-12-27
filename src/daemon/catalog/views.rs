//! What the catalog prepared from Spotify's replies.
use super::{
    TrackInfo, artist_albums::ArtistPage, artist_views::ArtistTracks, bounded::Bounded,
    replies::Key,
};
use crate::spotify::reads::{Resource, SongList};
use chrono::{DateTime, Utc};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

/// Views older than this are shown once more and prepared again.
pub(super) const FRESH_FOR: Duration = Duration::from_secs(300);
/// Names change rarely, but they are read with every key press.
const NAMES_FRESH_FOR: Duration = Duration::from_secs(30);
const MAX_ARTIST_PAGES: usize = 256;
const MAX_SONG_VIEWS: usize = 64;
pub(super) const MAX_LIST_SONGS: usize = 20_000;
const MAX_ARTIST_SONGS: usize = 40_000;
const MAX_TAG_LISTS: usize = 128;
const MAX_GATES: usize = 2048;

/// IDs by the name to show.
pub(super) type Names = BTreeMap<String, String>;

pub(super) struct Prepared<T> {
    pub(super) value: T,
    pub(super) at: Instant,
}
impl<T> Prepared<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            value,
            at: super::background::prepared_at(),
        }
    }
    pub(super) fn is_fresh(&self) -> bool {
        self.at.elapsed() < FRESH_FOR
    }
}

/// What later requests need from an album.
pub(super) struct KnownAlbum {
    pub(super) name: String,
    pub(super) track_uris: Vec<String>,
}

pub(super) struct Views {
    pub(super) albums: Mutex<HashMap<String, KnownAlbum>>,
    /// When the user added songs and albums, by URI.
    pub(super) added: Mutex<HashMap<String, DateTime<Utc>>>,
    playlists: Mutex<Option<(Instant, Names)>>,
    pub(super) people: Mutex<Option<(Instant, Names)>>,
    pub(super) tags: Mutex<Bounded<(String, String), Tags>>,
    pub(super) songs: Mutex<Bounded<SongList, Prepared<Arc<Vec<TrackInfo>>>>>,
    pub(super) artists: Mutex<Bounded<String, Prepared<ArtistTracks>>>,
    pub(super) artist_pages: Mutex<Bounded<(String, usize), Prepared<ArtistPage>>>,
    /// Counts edits, because lists requested before one must not be kept.
    pub(super) lists_version: AtomicU64,
    pub(super) artists_version: AtomicU64,
}
impl Default for Views {
    fn default() -> Self {
        Self {
            albums: Default::default(),
            added: Default::default(),
            playlists: Default::default(),
            people: Default::default(),
            tags: Mutex::new(Bounded::new(MAX_TAG_LISTS, usize::MAX)),
            songs: Mutex::new(Bounded::new(MAX_SONG_VIEWS, MAX_LIST_SONGS)),
            artists: Mutex::new(Bounded::new(MAX_SONG_VIEWS, MAX_ARTIST_SONGS)),
            artist_pages: Mutex::new(Bounded::new(MAX_ARTIST_PAGES, usize::MAX)),
            lists_version: AtomicU64::new(0),
            artists_version: AtomicU64::new(0),
        }
    }
}

/// The values of a tag, and when they were collected.
type Tags = (Instant, Vec<String>);

/// The value, unless it is too old.
pub(super) fn recent<T: Clone>(entry: Option<&(Instant, T)>) -> Option<T> {
    let (at, value) = entry?;
    (at.elapsed() < NAMES_FRESH_FOR).then(|| value.clone())
}

impl Views {
    pub(super) async fn clear(&self) {
        self.lists_version.fetch_add(1, Ordering::Relaxed);
        self.artists_version.fetch_add(1, Ordering::Relaxed);
        self.albums.lock().await.clear();
        self.added.lock().await.clear();
        *self.people.lock().await = None;
        *self.playlists.lock().await = None;
        self.tags.lock().await.clear();
        self.songs.lock().await.clear();
        self.artists.lock().await.clear();
        self.artist_pages.lock().await.clear();
    }

    pub(super) async fn playlists(&self) -> Option<Names> {
        recent(self.playlists.lock().await.as_ref())
    }
    pub(super) async fn keep_playlists(&self, version: u64, names: &Names) {
        let mut playlists = self.playlists.lock().await;
        if version == self.lists_version.load(Ordering::Relaxed) {
            *playlists = Some((Instant::now(), names.clone()));
        }
    }
    /// Forget which playlists there are, and whose.
    pub(super) async fn forget_playlists(&self) {
        self.lists_version.fetch_add(1, Ordering::Relaxed);
        *self.playlists.lock().await = None;
        *self.people.lock().await = None;
    }
    pub(super) async fn forget_songs(&self, list: &SongList) {
        self.lists_version.fetch_add(1, Ordering::Relaxed);
        self.songs.lock().await.remove(list);
    }

    /// Forget what was prepared from the last reply about a resource.
    pub(super) async fn forget_replaced(&self, resource: &Resource) {
        match resource {
            Resource::Songs(list) => self.forget_songs(list).await,
            Resource::ArtistAlbums(id) => {
                self.artists_version.fetch_add(1, Ordering::Relaxed);
                self.artists
                    .lock()
                    .await
                    .retain(|view| view.value.id != *id);
                let mut pages = self.artist_pages.lock().await;
                pages.retain(|view| view.value.id != *id);
            }
            _ => {}
        }
    }

    /// Replace the known dates of everything whose URI starts with `prefix`.
    pub(super) async fn set_added(
        &self,
        prefix: &str,
        entries: impl IntoIterator<Item = (String, DateTime<Utc>)>,
    ) {
        let mut dates = self.added.lock().await;
        dates.retain(|uri, _| !uri.starts_with(prefix));
        dates.extend(entries);
    }
}

/// Work that must not be done twice at the same time.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Gate {
    Reply(Key),
    Songs(SongList),
    ArtistTracks(String),
    ArtistPage(String, usize),
    Artwork(String),
}
#[derive(Default)]
pub(super) struct Gates(Mutex<HashMap<Gate, Weak<Mutex<()>>>>);
impl Gates {
    pub(super) async fn get(&self, gate: Gate) -> Arc<Mutex<()>> {
        let mut gates = self.0.lock().await;
        if gates.len() >= MAX_GATES {
            gates.retain(|_, lock| lock.strong_count() > 0);
        }
        if let Some(lock) = gates.get(&gate).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        gates.insert(gate, Arc::downgrade(&lock));
        lock
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unused_view_locks_are_removed() {
        let gates = Gates::default();
        let gate = |index: usize| Gate::Artwork(index.to_string());
        let used = gates.get(gate(MAX_GATES * 3)).await;
        for index in 0..MAX_GATES * 2 {
            drop(gates.get(gate(index)).await);
        }
        assert!(Arc::ptr_eq(&used, &gates.get(gate(MAX_GATES * 3)).await));
        assert!(gates.0.lock().await.len() <= MAX_GATES);
    }
}
