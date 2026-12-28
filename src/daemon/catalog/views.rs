//! What the catalog prepared from Spotify's replies.
use super::{
    TrackInfo,
    artist_albums::ArtistPage,
    artist_views::ArtistTracks,
    bounded::Bounded,
    cache::{Cache, Limits},
};
use crate::spotify::reads::{Resource, SongList};
use chrono::{DateTime, Utc};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

/// Views older than this are shown once more and prepared again.
pub(super) const FRESH_FOR: Duration = Duration::from_secs(300);
/// Names change rarely, but they are read with every key press.
const NAMES_FRESH_FOR: Duration = Duration::from_secs(30);
pub(super) const MAX_LIST_SONGS: usize = 20_000;

/// IDs by the name to show.
pub(super) type Names = BTreeMap<String, String>;

/// What later requests need from an album.
pub(super) struct KnownAlbum {
    pub(super) name: String,
    pub(super) track_uris: Vec<String>,
}

pub(super) struct Views {
    pub(super) albums: Mutex<Bounded<String, KnownAlbum>>,
    /// When the user added songs and albums, by URI.
    pub(super) added: Mutex<HashMap<String, DateTime<Utc>>>,
    pub(super) playlists: Cache<(), Names>,
    pub(super) people: Cache<(), Names>,
    /// The values of a tag that match a query.
    pub(super) tags: Cache<(String, String), Vec<String>>,
    pub(super) songs: Cache<SongList, Arc<Vec<TrackInfo>>>,
    /// By the artist's name.
    pub(super) artists: Cache<String, ArtistTracks>,
    pub(super) artist_pages: Cache<(String, usize), ArtistPage>,
}
impl Default for Views {
    fn default() -> Self {
        fn names<K: Clone + Eq + std::hash::Hash, V: Clone>(entries: usize) -> Cache<K, V> {
            let limits = Limits {
                entries,
                size: usize::MAX,
                fresh_for: NAMES_FRESH_FOR,
            };
            Cache::new(limits, |_| 0)
        }
        let limits = |entries, size| Limits {
            entries,
            size,
            fresh_for: FRESH_FOR,
        };
        Self {
            albums: Mutex::new(Bounded::new(4_096, 200_000)),
            added: Default::default(),
            playlists: names(1),
            people: names(1),
            tags: names(128),
            songs: Cache::new(limits(64, MAX_LIST_SONGS), |songs| songs.len()),
            artists: Cache::new(limits(64, 40_000), |artist| artist.songs.len()),
            artist_pages: Cache::new(limits(256, usize::MAX), |_| 0),
        }
    }
}

impl Views {
    pub(super) async fn clear(&self) {
        self.albums.lock().await.clear();
        self.added.lock().await.clear();
        self.forget_playlists().await;
        self.tags.clear().await;
        self.songs.clear().await;
        self.artists.clear().await;
        self.artist_pages.clear().await;
    }
    /// Forget which playlists there are, and whose.
    pub(super) async fn forget_playlists(&self) {
        self.playlists.clear().await;
        self.people.clear().await;
    }
    /// Forget what was prepared from the last reply about a resource.
    pub(super) async fn forget(&self, resource: &Resource) {
        match resource {
            Resource::Songs(list) => self.songs.remove(list).await,
            Resource::Playlists => self.forget_playlists().await,
            Resource::SavedAlbums => {
                self.albums.lock().await.clear();
                self.artists.clear().await;
                self.artist_pages.clear().await;
            }
            Resource::FollowedArtists => {
                self.artists.clear().await;
                self.artist_pages.clear().await;
            }
            Resource::ArtistAlbums(id) => {
                self.artists.retain(|artist| artist.id != *id).await;
                self.artist_pages.retain(|page| page.id != *id).await;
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
