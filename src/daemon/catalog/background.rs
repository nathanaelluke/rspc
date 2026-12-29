//! Background catalog prefetcher with foreground priority.
use super::{Catalog, TrackInfo};
use crate::spotify::reads::{Resource, SongList};
use anyhow::Result;
use std::{
    cell::Cell,
    collections::{HashSet, VecDeque},
    future::Future,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

tokio::task_local! {
    /// Set for all background work.
    static REQUESTS_LEFT: Cell<usize>;
    /// Set while `warm` runs; true once the current item used an old reply.
    static WARMING: Cell<bool>;
}

/// Age in seconds at which a reply is refreshed when the user needs it.
const FRESH_FOR: u64 = 300;
/// Warming accepts older ones, because the first visit refreshes them anyway.
const WARM_FOR: u64 = 24 * 60 * 60;
const REQUESTS_PER_PASS: usize = 128;
const MAX_PREPARED_SONGS: usize = 50_000;
const MAX_PREPARED_COVERS: usize = 256;

/// How old a reply may be before it is requested again.
pub(super) fn max_age(resource: &Resource) -> u64 {
    // The lists of the library show what is new, and they are only a few pages.
    if resource.is_library() || WARMING.try_with(|_| ()).is_err() {
        FRESH_FOR
    } else {
        WARM_FOR
    }
}

/// Note the age of a reply that is used now.
pub(super) fn used_reply(age: u64) {
    if age > FRESH_FOR {
        let _ = WARMING.try_with(|old| old.set(true));
    }
}

/// The time to record for a prepared view. One made from old replies counts as
/// outdated, so that the first visit shows it at once and then refreshes it.
pub(super) fn prepared_at() -> Instant {
    let now = Instant::now();
    if WARMING.try_with(Cell::get).unwrap_or(false) {
        now.checked_sub(Duration::from_secs(FRESH_FOR + 1))
            .unwrap_or(now)
    } else {
        now
    }
}

pub(super) fn is_background() -> bool {
    REQUESTS_LEFT.try_with(|_| ()).is_ok()
}
pub(super) fn has_budget() -> bool {
    REQUESTS_LEFT
        .try_with(|left| left.get() > 0)
        .unwrap_or(true)
}
/// Run a future at background priority (yielding to interactive UI requests)
/// without the per-pass warming request cap.
pub(crate) async fn run_unbounded<T>(future: impl Future<Output = T>) -> T {
    REQUESTS_LEFT.scope(Cell::new(usize::MAX), future).await
}
/// Run a future at background priority using the 24-hour prepared cache TTL.
pub(super) async fn run_prepared<T>(future: impl Future<Output = T>) -> T {
    WARMING.scope(Cell::new(false), run_unbounded(future)).await
}
pub(super) fn spend_request() {
    let _ = REQUESTS_LEFT.try_with(|left| left.set(left.get().saturating_sub(1)));
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum WarmItem {
    /// A page of a list, from this position.
    Songs(SongList, usize),
    Album(String),
    /// Releases of the artist with this name, from this position.
    Artist(String, usize),
    Cover(String),
}

/// What still has to be prepared.
#[derive(Default)]
pub(super) struct WarmPlan {
    pub(super) pending: VecDeque<WarmItem>,
    seen: HashSet<WarmItem>,
    covers: usize,
}
impl WarmPlan {
    fn push(&mut self, item: WarmItem) {
        let cover = matches!(item, WarmItem::Cover(_));
        if cover && self.covers >= MAX_PREPARED_COVERS || !self.seen.insert(item.clone()) {
            return;
        }
        self.covers += usize::from(cover);
        self.pending.push_back(item);
    }
}

pub struct WarmProgress {
    pub changed: bool,
    pub pending: bool,
}

impl Catalog {
    /// Prepare a part of the library. This continues where the last call stopped.
    pub async fn warm(self: &Arc<Self>) -> WarmProgress {
        let revision = self.content_revision.load(Ordering::Relaxed);
        let generation = self.replies.generation();
        let rules = self.settings.lock().rules.clone();
        let mut plan = std::mem::take(&mut *self.warming.lock().await);
        let pass = REQUESTS_LEFT.scope(Cell::new(REQUESTS_PER_PASS), async {
            if plan.pending.is_empty() {
                self.plan_library(&mut plan).await;
            }
            self.work_on(&mut plan).await;
        });
        WARMING.scope(Cell::new(false), pass).await;
        if plan.pending.is_empty() {
            plan = WarmPlan::default();
        }
        let mut saved = self.warming.lock().await;
        let current = generation == self.replies.generation();
        if current && self.settings.lock().rules == rules {
            *saved = plan;
        }
        WarmProgress {
            changed: self.content_revision.load(Ordering::Relaxed) != revision,
            pending: !saved.pending.is_empty(),
        }
    }

    /// Plan everything in the library, taking turns between playlists, albums and
    /// artists.
    async fn plan_library(self: &Arc<Self>, plan: &mut WarmPlan) {
        let (playlists, albums, artists) =
            tokio::join!(self.playlist_names(), self.saved_albums(), self.artists());
        let mut albums = albums.unwrap_or_default();
        albums.sort_by(|a, b| a.name.cmp(&b.name));
        let mut playlists = playlists.unwrap_or_default().into_values();
        let mut albums = albums.into_iter();
        let mut artists = artists.unwrap_or_default().into_iter();
        plan.push(WarmItem::Songs(SongList::Liked, 0));
        loop {
            let playlist = playlists.next();
            let playlist = playlist.map(|id| WarmItem::Songs(SongList::Playlist(id), 0));
            let album = albums.next().map(|album| WarmItem::Album(album.id));
            let artist = artists
                .next()
                .map(|artist| WarmItem::Artist(artist.name, 0));
            let round = [playlist, album, artist];
            if round.iter().all(Option::is_none) {
                return;
            }
            round.into_iter().flatten().for_each(|item| plan.push(item));
        }
    }

    /// Prepare items until there are none left, or no more requests are allowed.
    async fn work_on(self: &Arc<Self>, plan: &mut WarmPlan) {
        while let Some(item) = plan.pending.pop_front() {
            if !has_budget() || self.pace.is_paused() {
                plan.pending.push_front(item);
                return;
            }
            WARMING.with(|old| old.set(false));
            match self.prepare(&item).await {
                Ok(more) => more.into_iter().for_each(|item| plan.push(item)),
                Err(error) => {
                    log::debug!("preparing the library: {error}");
                    if !has_budget() || self.pace.is_paused() {
                        plan.pending.push_front(item);
                        return;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }

    /// Returns what to prepare next. Lists have a page per turn, so that a long
    /// one does not hold up the others.
    async fn prepare(self: &Arc<Self>, item: &WarmItem) -> Result<Vec<WarmItem>> {
        fn covers(tracks: Vec<TrackInfo>) -> impl Iterator<Item = WarmItem> {
            let covers = tracks.into_iter().filter_map(|track| track.image_url);
            covers.map(WarmItem::Cover)
        }
        match item {
            WarmItem::Songs(list, offset) => {
                let (tracks, next) = self.prepare_songs(list, *offset).await?;
                let next = next.map(|next| WarmItem::Songs(list.clone(), next));
                Ok(next.into_iter().chain(covers(tracks)).collect())
            }
            WarmItem::Album(id) => {
                if self.tracks.lock().await.len() >= MAX_PREPARED_SONGS {
                    return Ok(Vec::new());
                }
                Ok(covers(self.album_tracks(id).await?).collect())
            }
            WarmItem::Artist(name, offset) => {
                let page = self.spotify_artist_page(name, *offset).await?;
                let next = page.next.map(|next| WarmItem::Artist(name.clone(), next));
                let albums = page.album_ids.into_iter().map(WarmItem::Album);
                Ok(next.into_iter().chain(albums).collect())
            }
            WarmItem::Cover(uri) => {
                self.artwork(uri).await?;
                Ok(Vec::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};
    use crate::spotify::reads::{
        ArtistAlbums, FollowedArtists, List, PageOf, Playlists, SavedAlbums, Tracks,
    };

    fn cover(name: &str) -> String {
        format!("https://unreachable.invalid/{name}")
    }
    fn song_by(index: u32) -> TrackInfo {
        let name = format!("Artist {index:02}");
        TrackInfo {
            artists: vec![name.clone()],
            artist_refs: vec![credit(&format!("artist{index}"), &name)],
            album_id: Some(format!("album{index}")),
            image_url: Some(cover(&index.to_string())),
            ..song(index)
        }
    }
    fn save_cover(catalog: &Catalog, uri: &str) {
        let file = catalog.artwork_file(uri).unwrap();
        crate::paths::write_private_file_atomic(&file, b"cover").unwrap();
    }
    fn seed_song(catalog: &Catalog, song: &TrackInfo) {
        catalog.seed(&Tracks(vec![song.id.clone().unwrap()]), &vec![song.clone()]);
    }
    /// A library of artists with one release each. Everything is `age` seconds
    /// old.
    fn library(artists: u32, age: u64) -> (tempfile::TempDir, Arc<Catalog>) {
        let (dir, catalog) = offline();
        catalog.seed_list(Playlists, &[]);
        catalog.seed_list(SavedAlbums, &[]);
        catalog.seed_songs(SongList::Liked, &[]);
        let songs: Vec<_> = (0..artists).map(song_by).collect();
        let followed = songs.iter().map(|song| {
            let artist = &song.artist_refs[0];
            profile(artist.id.as_deref().unwrap(), &artist.name)
        });
        catalog.seed_list(FollowedArtists, &followed.collect::<Vec<_>>());
        for song in &songs {
            save_cover(&catalog, song.image_url.as_ref().unwrap());
            seed_song(&catalog, song);
            let artist = song.artist_refs[0].id.clone().unwrap();
            catalog.seed_old_list(ArtistAlbums(artist), &[album_of(&[song])], age);
        }
        (dir, catalog)
    }
    fn first_page<L: List>(list: L) -> PageOf<L> {
        PageOf { list, offset: 0 }
    }

    #[tokio::test]
    async fn day_old_replies_are_left_for_the_first_visit() {
        for (age, expected) in [(3600, false), (DAY + 60, true)] {
            let (_dir, catalog) = library(1, age);
            let before = *catalog.pace.next_background.lock().await;
            catalog.warm().await;
            let requested = *catalog.pace.next_background.lock().await != before;
            assert_eq!(requested, expected, "{age} seconds");
            // The page is shown at once, but a visit still refreshes it.
            let first = ("Artist 00".into(), 0);
            let page = catalog.views.artist_pages.get(&first).await;
            assert!(matches!(page, Some((_, false))));
        }
    }

    #[tokio::test]
    async fn every_artist_is_prepared() {
        let (_dir, catalog) = library(16, 0);
        assert!(!catalog.warm().await.pending);
        assert_eq!(catalog.views.artist_pages.len().await, 16);
        assert_eq!(catalog.tracks.lock().await.len(), 16);
    }

    #[tokio::test]
    async fn further_pages_of_an_artist_are_prepared() {
        let (_dir, catalog) = library(1, 0);
        let song = |index| TrackInfo {
            artists: vec!["Artist 00".into()],
            image_url: None,
            ..song_by(index)
        };
        let songs: Vec<_> = (0..101).map(song).collect();
        songs.iter().for_each(|song| seed_song(&catalog, song));
        let albums: Vec<_> = songs.iter().map(|song| album_of(&[song])).collect();
        catalog.seed_list(ArtistAlbums("artist0".into()), &albums);
        assert!(!catalog.warm().await.pending);
        catalog.forget_files().await;
        let page = catalog.artist_album_page("Artist 00", 100).await.unwrap();
        let songs = catalog.resolve(&page.albums[0].uri).await.unwrap();
        assert_eq!(songs[0].uri.as_deref(), Some("spotify:track:song100"));
    }

    #[tokio::test]
    async fn covers_of_albums_and_playlists_are_prepared() {
        let (_dir, catalog) = library(1, 0);
        catalog.seed_list(Playlists, &[playlist("mix", "Mix")]);
        let in_playlist = TrackInfo {
            image_url: Some(cover("playlist")),
            ..song(1)
        };
        catalog.seed_songs(playlist_songs("mix"), &[in_playlist]);
        save_cover(&catalog, &cover("playlist"));
        catalog.warm().await;
        catalog.forget_files().await;
        for name in ["0", "playlist"] {
            assert_eq!(*catalog.artwork(&cover(name)).await.unwrap(), b"cover");
        }
    }

    #[tokio::test]
    async fn a_prepared_page_does_not_wait_for_its_refresh() {
        let (_dir, catalog) = library(1, 600);
        let read = first_page(ArtistAlbums("artist0".into()));
        let key = catalog.replies.key(&read, &Default::default());
        let gate = catalog.requests.get(&key).await;
        let slots = catalog.pace.slots.acquire_many(4).await.unwrap();
        let worker = Arc::clone(&catalog);
        let refresh = tokio::spawn(run_unbounded(async move {
            worker.artist_album_page("Artist 00", 0).await
        }));
        tokio::time::timeout(Duration::from_secs(1), async {
            while gate.access.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let page = tokio::time::timeout(
            Duration::from_millis(500),
            catalog.artist_album_page("Artist 00", 0),
        );
        let page = page.await.expect("it waited for the refresh").unwrap();
        assert_eq!(page.albums.len(), 1);
        refresh.abort();
        drop(slots);
    }

    #[tokio::test]
    async fn foreground_promotes_a_paced_read_of_the_same_key() {
        for through_view in [true, false] {
            let catalog = Arc::new(Catalog::new(crate::spotify::Account::demo(), None));
            let page = first_page(SongList::Liked);
            // Hold the FIFO closed until both readers have finished.
            let fifo = catalog.pace.next_background.lock().await;
            let warm = run_unbounded(catalog.liked());
            tokio::pin!(warm);
            assert!(futures::poll!(&mut warm).is_pending());
            assert!(catalog.views.songs.is_preparing(&SongList::Liked).await);
            let key = catalog.replies.key(&page, &Default::default());
            assert!(catalog.requests.is_active(&key).await);
            // A reader that leaves before the worker resumes loses its priority.
            {
                let cancelled = catalog.liked();
                tokio::pin!(cancelled);
                assert!(futures::poll!(&mut cancelled).is_pending());
            }
            assert!(futures::poll!(&mut warm).is_pending());
            let interactive = async {
                if through_view {
                    catalog.liked().await.unwrap();
                } else {
                    catalog.read(&page).await.unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(2), async {
                let (result, ()) = tokio::join!(warm, interactive);
                result.unwrap();
            })
            .await
            .expect("the shared read waited for background pacing");
            drop(fifo);
            assert_eq!(catalog.pace.foreground.load(Ordering::Relaxed), 0);
            assert_eq!(catalog.pace.slots.available_permits(), 4);
        }
    }

    #[tokio::test]
    async fn foreground_request_preempts_background_sleep() {
        let (_dir, catalog) = offline();
        let later = Instant::now() + Duration::from_secs(60);
        *catalog.pace.next_background.lock().await = later;
        let permit = tokio::time::timeout(Duration::from_millis(100), catalog.pace.permit());
        drop(permit.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn one_slot_is_kept_for_the_user() {
        let (_dir, catalog) = offline();
        let held = [
            catalog.pace.permit().await.unwrap(),
            catalog.pace.permit().await.unwrap(),
            catalog.pace.permit().await.unwrap(),
        ];
        let background = Arc::clone(&catalog);
        let mut task = tokio::spawn(run_unbounded(async move {
            drop(background.pace.permit().await.unwrap());
        }));
        let waited = tokio::time::timeout(Duration::from_millis(60), &mut task).await;
        assert!(waited.is_err(), "it took the last slot");
        let permit = tokio::time::timeout(Duration::from_millis(100), catalog.pace.permit());
        drop((permit.await.unwrap().unwrap(), held));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_user_overtakes_waiting_background_work() {
        let (_dir, catalog) = offline();
        let soon = Instant::now() + Duration::from_millis(40);
        *catalog.pace.next_background.lock().await = soon;
        let waiting: Vec<_> = (0..4)
            .map(|_| {
                let catalog = Arc::clone(&catalog);
                tokio::spawn(run_unbounded(async move {
                    drop(catalog.pace.permit().await.unwrap());
                }))
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let foreground = catalog.pace.foreground();
        let permit = tokio::time::timeout(Duration::from_millis(300), catalog.pace.permit());
        drop(permit.await.unwrap().unwrap());
        assert!(waiting.iter().all(|task| !task.is_finished()));
        // A cancelled request must not keep its priority or its slot.
        drop(foreground);
        assert_eq!(catalog.pace.foreground.load(Ordering::Relaxed), 0);
        for task in waiting {
            task.abort();
            let _ = task.await;
        }
        assert_eq!(catalog.pace.slots.available_permits(), 4);
    }

    #[tokio::test]
    async fn only_requests_use_up_the_budget() {
        let (_dir, catalog) = offline();
        catalog.seed_songs(SongList::Liked, &[]);
        let work = async {
            drop(catalog.pace.permit().await.unwrap());
            assert!(!has_budget());
            assert!(catalog.pace.permit().await.is_err());
            assert!(catalog.read(&first_page(SongList::Liked)).await.is_ok());
        };
        REQUESTS_LEFT.scope(Cell::new(1), work).await;
        assert!(!is_background());
    }

    #[tokio::test]
    async fn preparing_continues_after_a_pause_and_past_errors() {
        let (_dir, catalog) = offline();
        let good = playlist_songs("mix");
        catalog.seed_songs(good.clone(), &[song(0)]);
        catalog.warming.lock().await.pending = VecDeque::from([
            WarmItem::Songs(playlist_songs("missing"), 0),
            WarmItem::Songs(good.clone(), 0),
        ]);
        catalog.pace.pause(Duration::from_secs(30));
        assert!(catalog.warm().await.pending);
        assert_eq!(catalog.warming.lock().await.pending.len(), 2);
        catalog.pace.pause(Duration::ZERO);
        assert!(!catalog.warm().await.pending);
        assert!(catalog.views.songs.get(&good).await.is_some());
    }

    #[tokio::test]
    async fn a_prepared_library_needs_no_files() {
        let (_dir, catalog) = offline();
        catalog.seed_list(Playlists, &[playlist("mix", "Mix")]);
        catalog.seed_songs(playlist_songs("mix"), &[song(0)]);
        catalog.seed_songs(SongList::Liked, &[]);
        let album = album_of(&[&song(1)]);
        catalog.seed_list(SavedAlbums, std::slice::from_ref(&album));
        catalog.seed_list(FollowedArtists, &[profile("artist1", "Some Artist")]);
        catalog.seed_list(ArtistAlbums("artist1".into()), &[album]);
        seed_song(&catalog, &song(1));
        catalog.warm().await;
        catalog.forget_files().await;
        assert_eq!(catalog.album_tracks("album1").await.unwrap().len(), 1);
        assert_eq!(catalog.playlist_tracks("Mix").await.unwrap().len(), 1);
        let page = catalog.artist_album_page("Some Artist", 0).await;
        assert_eq!(page.unwrap().albums.len(), 1);
    }
}
