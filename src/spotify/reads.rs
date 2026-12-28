//! Everything rspc reads from Spotify and keeps in its cache.
use super::{
    catalog::{self, collection, playlists, search},
    client::Client,
    demo::Demo,
    people,
    records::{Album, Page, Playlist, Profile, SearchResults},
    request::Window,
};
use crate::{config::PlaylistExclusions, model::TrackInfo};
use anyhow::Result;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::future::Future;

pub const PAGE_SIZE: usize = 100;

/// A list of songs that the user can change.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SongList {
    Liked,
    Playlist(String),
}

/// What a cached reply is about. An edit makes all replies about it outdated.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Resource {
    Songs(SongList),
    SavedAlbums,
    FollowedArtists,
    Playlists,
    FollowedPeople,
    PublicPlaylists(String),
    Tracks(Vec<String>),
    Album(String),
    ArtistAlbums(String),
    Search(Search),
}
impl Resource {
    /// Whether it lists something that the user saved or follows.
    pub fn is_library(&self) -> bool {
        matches!(
            self,
            Self::Songs(SongList::Liked)
                | Self::SavedAlbums
                | Self::FollowedArtists
                | Self::Playlists
                | Self::FollowedPeople
        )
    }
}

pub trait Read: Clone + Send + Sync + 'static {
    type Reply: Serialize + DeserializeOwned + Send + Sync;

    fn resource(&self) -> Resource;
    /// The first item that a page of a list asks for.
    fn offset(&self) -> usize {
        0
    }
    fn send(
        &self,
        client: &Client,
        exclusions: &PlaylistExclusions,
    ) -> impl Future<Output = Result<Self::Reply>> + Send;
    fn demo(&self, demo: &Demo, exclusions: &PlaylistExclusions) -> Result<Self::Reply>;
}

/// Something that is read in pages.
pub trait List: Clone + Send + Sync + 'static {
    type Item: Clone + Serialize + DeserializeOwned + Send + Sync + 'static;

    fn resource(&self) -> Resource;
    fn page(
        &self,
        client: &Client,
        window: Window,
        exclusions: &PlaylistExclusions,
    ) -> impl Future<Output = Result<Page<Self::Item>>> + Send;
    fn demo(&self, demo: &Demo, exclusions: &PlaylistExclusions) -> Result<Vec<Self::Item>>;
}

#[derive(Clone)]
pub struct PageOf<L> {
    pub list: L,
    pub offset: usize,
}
impl<L: List> Read for PageOf<L> {
    type Reply = Page<L::Item>;

    fn resource(&self) -> Resource {
        self.list.resource()
    }
    fn offset(&self) -> usize {
        self.offset
    }
    async fn send(&self, client: &Client, exclusions: &PlaylistExclusions) -> Result<Self::Reply> {
        let window = Window {
            offset: self.offset,
            limit: PAGE_SIZE,
        };
        self.list.page(client, window, exclusions).await
    }
    fn demo(&self, demo: &Demo, exclusions: &PlaylistExclusions) -> Result<Self::Reply> {
        let all = self.list.demo(demo, exclusions)?;
        let page = all.iter().skip(self.offset).take(PAGE_SIZE);
        Ok(Page {
            items: page.cloned().collect(),
            total: all.len(),
        })
    }
}

impl List for SongList {
    /// Playlists can also contain podcasts, local files and songs that are gone.
    /// They stay in the list as `None`, because edits name songs by position.
    type Item = Option<TrackInfo>;

    fn resource(&self) -> Resource {
        Resource::Songs(self.clone())
    }
    async fn page(
        &self,
        client: &Client,
        window: Window,
        _: &PlaylistExclusions,
    ) -> Result<Page<Self::Item>> {
        match self {
            Self::Liked => collection::saved_tracks(client, window).await,
            Self::Playlist(id) => playlists::songs(client, id, window).await,
        }
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Vec<Self::Item>> {
        Ok(demo.songs(self)?.into_iter().map(Some).collect())
    }
}

#[derive(Clone)]
pub struct SavedAlbums;
impl List for SavedAlbums {
    type Item = Album;

    fn resource(&self) -> Resource {
        Resource::SavedAlbums
    }
    async fn page(
        &self,
        client: &Client,
        window: Window,
        _: &PlaylistExclusions,
    ) -> Result<Page<Album>> {
        collection::saved_albums(client, window).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Vec<Album>> {
        Ok(demo.saved_albums())
    }
}

#[derive(Clone)]
pub struct FollowedArtists;
impl List for FollowedArtists {
    type Item = Profile;

    fn resource(&self) -> Resource {
        Resource::FollowedArtists
    }
    async fn page(
        &self,
        client: &Client,
        window: Window,
        _: &PlaylistExclusions,
    ) -> Result<Page<Profile>> {
        collection::followed_artists(client, window).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Vec<Profile>> {
        Ok(demo.followed_artists())
    }
}

/// The user's playlists, without the ones that the config excludes.
#[derive(Clone)]
pub struct Playlists;
impl List for Playlists {
    type Item = Playlist;

    fn resource(&self) -> Resource {
        Resource::Playlists
    }
    async fn page(
        &self,
        client: &Client,
        window: Window,
        exclusions: &PlaylistExclusions,
    ) -> Result<Page<Playlist>> {
        playlists::user_playlists(client, window, exclusions).await
    }
    fn demo(&self, demo: &Demo, exclusions: &PlaylistExclusions) -> Result<Vec<Playlist>> {
        let mut playlists = demo.playlists();
        playlists.retain(|list| !exclusions.playlist(&list.uri(), &list.name));
        Ok(playlists)
    }
}

/// The releases of the artist with this ID.
#[derive(Clone)]
pub struct ArtistAlbums(pub String);
impl List for ArtistAlbums {
    type Item = Album;

    fn resource(&self) -> Resource {
        Resource::ArtistAlbums(self.0.clone())
    }
    async fn page(
        &self,
        client: &Client,
        window: Window,
        _: &PlaylistExclusions,
    ) -> Result<Page<Album>> {
        catalog::artist_albums(client, &self.0, window).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Vec<Album>> {
        Ok(demo.artist_albums(&self.0))
    }
}

/// Songs by ID, at most 100. Songs that Spotify no longer offers are left out.
#[derive(Clone)]
pub struct Tracks(pub Vec<String>);
impl Read for Tracks {
    type Reply = Vec<TrackInfo>;

    fn resource(&self) -> Resource {
        Resource::Tracks(self.0.clone())
    }
    async fn send(&self, client: &Client, _: &PlaylistExclusions) -> Result<Self::Reply> {
        let uris: Vec<_> = self
            .0
            .iter()
            .map(|id| format!("spotify:track:{id}"))
            .collect();
        catalog::tracks(client, &uris).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Self::Reply> {
        Ok(demo.tracks(&self.0))
    }
}

/// The album with this ID.
#[derive(Clone)]
pub struct AlbumById(pub String);
impl Read for AlbumById {
    type Reply = Album;

    fn resource(&self) -> Resource {
        Resource::Album(self.0.clone())
    }
    async fn send(&self, client: &Client, _: &PlaylistExclusions) -> Result<Album> {
        catalog::album(client, &self.0).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Album> {
        demo.album(&self.0)
    }
}

/// Listeners that the user follows, not artists.
#[derive(Clone)]
pub struct FollowedPeople;
impl Read for FollowedPeople {
    type Reply = Vec<Profile>;

    fn resource(&self) -> Resource {
        Resource::FollowedPeople
    }
    async fn send(&self, client: &Client, _: &PlaylistExclusions) -> Result<Self::Reply> {
        people::following(client).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Self::Reply> {
        Ok(demo.people())
    }
}

/// The playlists on the profile of the listener with this user name.
#[derive(Clone)]
pub struct PublicPlaylists(pub String);
impl Read for PublicPlaylists {
    type Reply = Vec<Playlist>;

    fn resource(&self) -> Resource {
        Resource::PublicPlaylists(self.0.clone())
    }
    async fn send(&self, client: &Client, _: &PlaylistExclusions) -> Result<Self::Reply> {
        people::public_playlists(client, &self.0).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<Self::Reply> {
        Ok(demo.playlists())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SearchFor {
    Tracks,
    Playlists,
    Everything,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Search {
    pub text: String,
    pub kind: SearchFor,
    /// The most results per category, up to 50.
    pub limit: usize,
}
impl Read for Search {
    type Reply = SearchResults;

    fn resource(&self) -> Resource {
        Resource::Search(self.clone())
    }
    async fn send(&self, client: &Client, _: &PlaylistExclusions) -> Result<SearchResults> {
        search::search(client, self).await
    }
    fn demo(&self, demo: &Demo, _: &PlaylistExclusions) -> Result<SearchResults> {
        // The daemon checks which of these match.
        let tracks = if matches!(self.kind, SearchFor::Tracks | SearchFor::Everything) {
            demo.all_tracks()
        } else {
            Vec::new()
        };
        let playlists = if matches!(self.kind, SearchFor::Playlists | SearchFor::Everything) {
            demo.playlists()
        } else {
            Vec::new()
        };
        let (albums, artists) = if self.kind == SearchFor::Everything {
            (demo.saved_albums(), demo.followed_artists())
        } else {
            (Vec::new(), Vec::new())
        };
        Ok(SearchResults {
            tracks,
            albums,
            artists,
            playlists,
        })
    }
}
