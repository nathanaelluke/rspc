//! Liked songs and the songs in playlists.
use super::{
    Catalog, TrackInfo, background, filter,
    views::{Gate, MAX_LIST_SONGS, Prepared},
};
use crate::spotify::reads::{PAGE_SIZE, PageOf, SongList};
use anyhow::Result;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, atomic::Ordering},
};

const MAX_MATCHES: usize = 50;

impl Catalog {
    /// Search the lists that are already loaded, liked songs first.
    pub(super) async fn cached_matches(
        &self,
        filters: &[filter::Predicate],
    ) -> Result<Vec<TrackInfo>> {
        // Sorted, so that the results keep their order while the user types.
        let lists: BTreeMap<_, _> = self
            .views
            .songs
            .lock()
            .await
            .iter()
            .map(|(list, view)| (list.clone(), Arc::clone(&view.value)))
            .collect();
        let filters = filters.to_vec();
        let search = move || {
            let mut seen = HashSet::new();
            let tracks = lists.values().flat_map(|tracks| tracks.iter());
            let matching = tracks.filter(|track| {
                let Some(uri) = track.uri.as_deref() else {
                    return false;
                };
                track.is_playable && seen.insert(uri) && filter::matches(track, &filters, true)
            });
            matching.take(MAX_MATCHES).cloned().collect()
        };
        Ok(tokio::task::spawn_blocking(search).await?)
    }

    /// The songs in a list. An old view is returned at once and refreshed in the
    /// background.
    pub(super) async fn songs(self: &Arc<Self>, list: &SongList) -> Result<Arc<Vec<TrackInfo>>> {
        let cached = {
            let mut views = self.views.songs.lock().await;
            let view = views.get(list);
            view.map(|view| (Arc::clone(&view.value), view.is_fresh()))
        };
        match cached {
            Some((tracks, true)) => Ok(tracks),
            Some((tracks, false)) if background::is_background() => {
                self.load_songs(list).await.or(Ok(tracks))
            }
            Some((tracks, false)) => {
                let catalog = Arc::clone(self);
                let list = list.clone();
                tokio::spawn(background::run(async move {
                    if let Err(error) = catalog.load_songs(&list).await {
                        log::debug!("refreshing a list of songs: {error}");
                    }
                }));
                Ok(tracks)
            }
            None => self.load_songs(list).await,
        }
    }

    async fn load_songs(self: &Arc<Self>, list: &SongList) -> Result<Arc<Vec<TrackInfo>>> {
        let gate = self.gates.get(Gate::Songs(list.clone())).await;
        let _guard = gate.lock().await;
        if let Some(view) = self.views.songs.lock().await.get(list)
            && view.is_fresh()
        {
            return Ok(Arc::clone(&view.value));
        }
        let version = self.views.lists_version.load(Ordering::Relaxed);
        let current = || version == self.views.lists_version.load(Ordering::Relaxed);
        let songs = self
            .all(list.clone())
            .await?
            .into_iter()
            .flatten()
            .collect();
        let songs = Arc::new(self.remember(songs).await);
        if *list == SongList::Liked && current() {
            let dates = songs
                .iter()
                .filter_map(|track| Some((track.uri.clone()?, track.added_at?)));
            self.views.set_added("spotify:track:", dates).await;
        }
        let mut views = self.views.songs.lock().await;
        if current() {
            views.insert(list.clone(), Prepared::new(Arc::clone(&songs)), songs.len());
        }
        Ok(songs)
    }

    /// Load the page of a list that starts at `offset`, and the whole list after
    /// its last page. Returns the page and where the next one starts.
    pub(super) async fn prepare_songs(
        self: &Arc<Self>,
        list: &SongList,
        offset: usize,
    ) -> Result<(Vec<TrackInfo>, Option<usize>)> {
        let page = PageOf {
            list: list.clone(),
            offset,
        };
        let page = self.read(&page).await?;
        if page.total > MAX_LIST_SONGS {
            return Ok((Vec::new(), None));
        }
        let next = offset + PAGE_SIZE;
        let next = (next < page.total).then_some(next);
        if next.is_none() {
            self.songs(list).await?;
        }
        Ok((page.items.into_iter().flatten().collect(), next))
    }
}
