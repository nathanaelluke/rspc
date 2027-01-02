//! Loads the library before the user opens it.
use super::{
    Catalog, TrackInfo,
    requests::{DAY, MAX_ITEMS, in_advance},
};
use crate::spotify::{
    reads::{PAGE_SIZE, Resource, SongList},
    records::{Album, Page, Playlist},
};
use anyhow::Result;
use futures::{StreamExt, stream};
use serde::de::IgnoredAny;
use std::{collections::HashSet, sync::Arc};

const MAX_COVERS: usize = 256;
/// Some people have hundreds of public playlists. The others load when the cursor
/// comes near.
const MAX_PUBLIC_PLAYLISTS: usize = 100;

enum Item {
    Songs(SongList),
    /// By ID.
    Person(String),
    Albums,
    /// By ID.
    Artist(String),
}

/// What is only known after its parent was loaded.
#[derive(Default)]
struct Later {
    public_playlists: Vec<String>,
    covers: Vec<String>,
}
impl Later {
    fn add_covers(&mut self, songs: Vec<TrackInfo>) {
        self.covers
            .extend(songs.into_iter().filter_map(|song| song.image_url));
    }
}

impl Catalog {
    /// Load everything that is not in the cache yet. This takes a while, because
    /// it lets the user go first.
    pub async fn warm(self: &Arc<Self>) {
        let mut later = Later::default();
        in_advance(DAY, async {
            for item in self.library().await {
                let done = self.prepare(item, &mut later).await;
                self.prepared(done).await;
            }
        })
        .await;
        let mut known = HashSet::new();
        later.public_playlists.retain(|id| known.insert(id.clone()));
        let public_playlists = in_advance(
            7 * DAY,
            stream::iter(later.public_playlists).for_each_concurrent(3, async |id| {
                let songs = Resource::Songs(SongList::Playlist(id));
                self.prepared(self.all::<IgnoredAny>(&songs).await).await;
            }),
        );
        public_playlists.await;
        later.covers.retain(|url| known.insert(url.clone()));
        in_advance(DAY, async {
            for url in later.covers.iter().take(MAX_COVERS) {
                self.prepared(self.artwork(url).await).await;
            }
        })
        .await;
    }
    async fn prepared<T>(&self, result: Result<T>) {
        if let Err(error) = result {
            log::debug!("preparing the library: {error:#}");
        }
        tokio::time::sleep(self.pace.pause_left()).await;
    }

    /// Everything in the library. What takes few requests comes first.
    async fn library(self: &Arc<Self>) -> Vec<Item> {
        let (playlists, people, artists) =
            tokio::join!(self.playlist_names(), self.people(), self.artists());
        let playlists = playlists.unwrap_or_default().into_values();
        let people = people.unwrap_or_default().into_values();
        let artists = artists.unwrap_or_default().into_iter();
        std::iter::once(Item::Songs(SongList::Liked))
            .chain(playlists.map(|id| Item::Songs(SongList::Playlist(id))))
            .chain(people.map(Item::Person))
            .chain([Item::Albums])
            .chain(artists.map(|artist| Item::Artist(artist.id)))
            .collect()
    }

    async fn prepare(self: &Arc<Self>, item: Item, later: &mut Later) -> Result<()> {
        match item {
            Item::Songs(list) => later.add_covers(self.songs(list).await?),
            Item::Albums => later.add_covers(self.saved_songs().await?),
            Item::Person(id) => {
                let playlists = Resource::PublicPlaylists(id);
                let playlists: Vec<Playlist> = self.read(&playlists, 0).await?;
                let playlists = playlists.into_iter().take(MAX_PUBLIC_PLAYLISTS);
                later.public_playlists.extend(playlists.map(|list| list.id));
            }
            Item::Artist(id) => {
                let (releases, mut offset) = (Resource::ArtistAlbums(id), 0);
                loop {
                    let page: Page<Album> = self.read(&releases, offset).await?;
                    if page.items.is_empty() {
                        break;
                    }
                    self.keep_albums(&page.items);
                    // All at once, which takes far fewer requests than each album.
                    later.add_covers(self.songs_on(page.items).await?);
                    offset += PAGE_SIZE;
                    if offset >= page.total || offset >= MAX_ITEMS {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}
