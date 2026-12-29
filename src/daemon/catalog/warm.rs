//! Loads the library before the user opens it.
use super::{Catalog, TrackInfo, requests::in_advance};
use crate::spotify::{
    reads::{PAGE_SIZE, Resource, SongList},
    records::{Album, Page},
};
use anyhow::Result;
use std::{collections::HashSet, sync::Arc};

const MAX_COVERS: usize = 256;

enum Item {
    Songs(SongList),
    Album(String),
    /// By ID.
    Artist(String),
}

impl Catalog {
    /// Load everything that is not in the cache yet. This takes a while, because
    /// it lets the user go first.
    pub async fn warm(self: &Arc<Self>) {
        in_advance(async {
            let mut covers = HashSet::new();
            for item in self.library().await {
                tokio::time::sleep(self.pace.pause_left()).await;
                if let Err(error) = self.prepare(item, &mut covers).await {
                    log::debug!("preparing the library: {error:#}");
                }
            }
        })
        .await;
    }

    /// Everything in the library, taking turns between playlists, albums and
    /// artists.
    async fn library(self: &Arc<Self>) -> Vec<Item> {
        let (playlists, albums, artists) =
            tokio::join!(self.playlist_names(), self.saved_albums(), self.artists());
        let mut albums = albums.unwrap_or_default();
        albums.sort_by(|a, b| a.name.cmp(&b.name));
        let playlists = playlists.unwrap_or_default().into_values();
        let mut playlists = playlists.map(|id| Item::Songs(SongList::Playlist(id)));
        let mut albums = albums.into_iter().map(|album| Item::Album(album.id));
        let artists = artists.unwrap_or_default().into_iter();
        let mut artists = artists.map(|artist| Item::Artist(artist.id));
        let mut items = vec![Item::Songs(SongList::Liked)];
        loop {
            let length = items.len();
            items.extend(playlists.next());
            items.extend(albums.next());
            items.extend(artists.next());
            if items.len() == length {
                return items;
            }
        }
    }

    async fn prepare(self: &Arc<Self>, item: Item, covers: &mut HashSet<String>) -> Result<()> {
        match item {
            Item::Songs(list) => self.prepare_covers(self.songs(list).await?, covers).await,
            Item::Album(id) => {
                self.prepare_covers(self.album_tracks(&id).await?, covers)
                    .await
            }
            Item::Artist(id) => {
                let (releases, mut offset) = (Resource::ArtistAlbums(id), 0);
                loop {
                    let page: Page<Album> = self.read(&releases, offset).await?;
                    self.keep_albums(&page.items);
                    for album in page.items {
                        self.prepare_covers(self.album_tracks(&album.id).await?, covers)
                            .await?;
                    }
                    offset += PAGE_SIZE;
                    if offset >= page.total {
                        return Ok(());
                    }
                }
            }
        }
    }
    async fn prepare_covers(
        &self,
        songs: Vec<TrackInfo>,
        covers: &mut HashSet<String>,
    ) -> Result<()> {
        for url in songs.into_iter().filter_map(|song| song.image_url) {
            if covers.len() < MAX_COVERS && covers.insert(url.clone()) {
                self.artwork(&url).await?;
            }
        }
        Ok(())
    }
}
