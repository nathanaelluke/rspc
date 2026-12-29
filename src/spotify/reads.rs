//! What can be read from Spotify, and by whom.
use super::{
    catalog, client::Client, collection, demo::Demo, people, playlists, records::SearchResults,
};
use crate::config::PlaylistExclusions;
use anyhow::Result;
use serde::Serialize;

pub const PAGE_SIZE: usize = 100;

/// A list of songs that the user can change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum SongList {
    Liked,
    Playlist(String),
}

/// What a request is about, and what it is cached under. An edit makes all
/// replies about it outdated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Resource {
    /// Pages of `Option<TrackInfo>`. Playlists can also contain podcasts, local
    /// files and songs that are gone. They stay in the list as `None`, because
    /// edits name songs by position.
    Songs(SongList),
    /// Pages of `Album`.
    SavedAlbums,
    /// Pages of `Profile`.
    FollowedArtists,
    /// Pages of `Playlist`, without the ones that the config excludes.
    Playlists,
    /// `Vec<Profile>` of the listeners that the user follows.
    FollowedPeople,
    /// `Vec<Playlist>` from the profile of the listener with this user name.
    PublicPlaylists(String),
    /// `Vec<TrackInfo>` by ID, at most 100. Songs that Spotify no longer offers
    /// are left out.
    Tracks(Vec<String>),
    /// An `Album` by ID.
    Album(String),
    /// Pages of `Album`: the releases of the artist with this ID.
    ArtistAlbums(String),
    /// `SearchResults`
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum SearchFor {
    Tracks,
    Playlists,
    Everything,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Search {
    pub text: String,
    pub kind: SearchFor,
    /// The most results per category, up to 50.
    pub limit: usize,
}

fn json(reply: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(reply)?)
}

pub(super) async fn from_spotify(
    client: &Client,
    resource: &Resource,
    offset: usize,
    rules: &PlaylistExclusions,
) -> Result<String> {
    use Resource::*;
    match resource {
        Songs(SongList::Liked) => json(&collection::saved_tracks(client, offset).await?),
        Songs(SongList::Playlist(id)) => json(&playlists::songs(client, id, offset).await?),
        SavedAlbums => json(&collection::saved_albums(client, offset).await?),
        FollowedArtists => json(&collection::followed_artists(client, offset).await?),
        Playlists => json(&playlists::user_playlists(client, offset, rules).await?),
        FollowedPeople => json(&people::following(client).await?),
        PublicPlaylists(user) => json(&people::public_playlists(client, user).await?),
        Tracks(ids) => {
            let uris: Vec<_> = ids.iter().map(|id| format!("spotify:track:{id}")).collect();
            json(&catalog::tracks(client, &uris).await?)
        }
        Album(id) => json(&catalog::album(client, id).await?),
        ArtistAlbums(id) => json(&catalog::artist_albums(client, id, offset).await?),
        Search(search) => json(&catalog::search(client, search).await?),
    }
}

/// The lists of the demo are shorter than a page.
pub(super) fn from_demo(
    demo: &Demo,
    resource: &Resource,
    offset: usize,
    rules: &PlaylistExclusions,
) -> Result<String> {
    use Resource::*;
    fn page<T: Clone + Serialize>(items: &[T], offset: usize) -> Result<String> {
        json(&super::records::Page::of(items, offset))
    }
    match resource {
        Songs(list) => page(&demo.songs(list)?, offset),
        SavedAlbums => page(&demo.saved_albums(), offset),
        FollowedArtists => page(&demo.followed_artists(), offset),
        Playlists => {
            let mut playlists = demo.playlists();
            playlists.retain(|list| !rules.playlist(&list.uri(), &list.name));
            page(&playlists, offset)
        }
        FollowedPeople => json(&demo.people()),
        PublicPlaylists(_) => json(&demo.playlists()),
        Tracks(ids) => json(&demo.tracks(ids)),
        Album(id) => json(&demo.album(id)?),
        ArtistAlbums(id) => page(&demo.artist_albums(id), offset),
        // The daemon checks which of these match.
        Search(search) => json(&match search.kind {
            SearchFor::Tracks => SearchResults {
                tracks: super::demo::tracks(),
                ..Default::default()
            },
            SearchFor::Playlists => SearchResults {
                playlists: demo.playlists(),
                ..Default::default()
            },
            SearchFor::Everything => SearchResults {
                tracks: super::demo::tracks(),
                albums: demo.saved_albums(),
                artists: demo.followed_artists(),
                playlists: demo.playlists(),
            },
        }),
    }
}
