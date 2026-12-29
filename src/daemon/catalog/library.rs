//! The user's songs, albums and artists, and the songs of any album.
use super::{Catalog, Folder, TrackInfo, check_id};
use crate::{
    model::LibraryItem,
    spotify::{
        CollectionEdit,
        reads::{PAGE_SIZE, Resource, SongList},
        records::{Album, Profile},
    },
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

impl Catalog {
    pub(super) async fn songs(self: &Arc<Self>, list: SongList) -> Result<Vec<TrackInfo>> {
        let songs = self.all::<Option<_>>(&Resource::Songs(list)).await?;
        Ok(self.remember(songs.into_iter().flatten().collect()))
    }
    pub async fn liked(self: &Arc<Self>) -> Result<Vec<TrackInfo>> {
        let songs = self.songs(SongList::Liked).await?;
        let dates = songs
            .iter()
            .filter_map(|song| Some((song.uri.clone()?, song.added_at?)));
        self.set_added("spotify:track:", dates);
        Ok(songs)
    }
    pub fn recent(&self) -> Vec<TrackInfo> {
        self.remember(self.account.recent())
    }
    pub async fn saved_albums(self: &Arc<Self>) -> Result<Vec<Album>> {
        let albums: Vec<Album> = self.all(&Resource::SavedAlbums).await?;
        let dates = albums
            .iter()
            .filter_map(|album| Some((album.uri(), album.added_at?)));
        self.set_added("spotify:album:", dates);
        self.keep_albums(&albums);
        Ok(albums)
    }
    /// Replace the known dates of everything whose URI starts with `prefix`.
    pub(super) fn set_added(
        &self,
        prefix: &str,
        entries: impl Iterator<Item = (String, DateTime<Utc>)>,
    ) {
        let mut dates = self.added.lock();
        dates.retain(|uri, _| !uri.starts_with(prefix));
        dates.extend(entries);
    }
    /// The artists that the user follows, by name.
    pub async fn artists(self: &Arc<Self>) -> Result<Vec<Profile>> {
        let mut artists: Vec<Profile> = self.all(&Resource::FollowedArtists).await?;
        // Pages can overlap if the list changed between them.
        let mut known = HashSet::new();
        artists.retain(|artist| known.insert(artist.id.clone()));
        artists.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(artists)
    }
    /// Find an artist by name, first among those that the user follows.
    pub(super) async fn artist_id(self: &Arc<Self>, name: &str) -> Result<Option<String>> {
        let artists = self.artists().await?;
        if let Some(artist) = artists.into_iter().find(|artist| artist.name == name) {
            return Ok(Some(artist.id));
        }
        let songs = self.tracks.lock();
        let mut credits = songs.values().flat_map(|song| &song.artist_refs);
        Ok(credits.find_map(|artist| artist.id.clone().filter(|_| artist.name == name)))
    }

    pub(super) async fn album(self: &Arc<Self>, id: &str) -> Result<Album> {
        check_id(id)?;
        let known = self.albums.lock().get(id).cloned();
        match known {
            Some(album) => Ok(album),
            None => self.read(&Resource::Album(id.to_owned()), 0).await,
        }
    }
    pub async fn album_tracks(self: &Arc<Self>, id: &str) -> Result<Vec<TrackInfo>> {
        let album = self.album(id).await?;
        self.songs_on(vec![album]).await
    }
    /// The songs with the date when they or their album were added.
    pub(super) async fn songs_on(self: &Arc<Self>, albums: Vec<Album>) -> Result<Vec<TrackInfo>> {
        let uris: Vec<_> = albums
            .into_iter()
            .flat_map(|album| album.track_uris)
            .collect();
        let mut songs: HashMap<_, _> = {
            let known = self.tracks.lock();
            let known = |uri: &String| Some((uri.clone(), known.get(uri)?.clone()));
            uris.iter().filter_map(known).collect()
        };
        let mut requested = HashSet::new();
        let missing: Vec<_> = uris
            .iter()
            .filter(|uri| !songs.contains_key(*uri) && requested.insert(*uri))
            .filter_map(|uri| Some(uri.strip_prefix("spotify:track:")?.to_owned()))
            .collect();
        let found: Vec<Vec<_>> = stream::iter(missing.chunks(PAGE_SIZE).map(<[_]>::to_vec))
            .map(|ids| async move { self.read(&Resource::Tracks(ids), 0).await })
            .buffered(4)
            .try_collect()
            .await?;
        let found = self.remember(found.concat()).into_iter();
        songs.extend(found.filter_map(|song| Some((song.uri.clone()?, song))));
        // The dates of known songs can be from a playlist, which does not count.
        let added = self.added.lock();
        let with_date = |uri: &String| {
            let mut song = songs.get(uri)?.clone();
            let album = song.album_id.as_ref();
            let album = album.and_then(|id| added.get(&format!("spotify:album:{id}")));
            song.added_at = added.get(uri).into_iter().chain(album).min().copied();
            Some(song)
        };
        Ok(uris.iter().filter_map(with_date).collect())
    }

    /// Returns how many songs were added and removed.
    pub async fn edit_liked(
        &self,
        uris: &[String],
        edit: CollectionEdit,
    ) -> Result<(usize, usize)> {
        ensure!(!uris.is_empty(), "No songs selected");
        ensure!(
            uris.iter().all(|uri| uri.starts_with("spotify:track:")),
            "Only songs from Spotify can be liked"
        );
        let result = self.account.edit_saved(uris, edit).await;
        self.edited(&Resource::Songs(SongList::Liked), result)
    }
    /// Save or remove an album or artist. Returns how many entries changed.
    pub async fn update_saved_item(&self, uri: &str, edit: CollectionEdit) -> Result<usize> {
        let resource = if uri.starts_with("spotify:artist:") {
            Resource::FollowedArtists
        } else if uri.starts_with("spotify:album:") {
            Resource::SavedAlbums
        } else {
            bail!("Select a Spotify album or artist");
        };
        let result = self.account.edit_saved(&[uri.to_owned()], edit).await;
        let (added, removed) = self.edited(&resource, result)?;
        Ok(added + removed)
    }
    /// Load what was edited again.
    pub(super) fn edited<T>(&self, resource: &Resource, result: Result<T>) -> Result<T> {
        match result {
            Ok(_) => self.store.forget(resource),
            Err(_) => self.store.expire(resource),
        }
        result
    }

    /// The albums and artists that belong to a song or folder, and whether they
    /// are saved.
    pub async fn library_items(self: &Arc<Self>, path: &str) -> Result<Vec<LibraryItem>> {
        let mut items = BTreeMap::new();
        let album = |id: &str, name: String| (format!("spotify:album:{id}"), name);
        let artist = |id: &str, name: String| (format!("spotify:artist:{id}"), name);
        match Folder::parse(path)? {
            Some(Folder::Album(name)) => {
                let saved = self.saved_albums().await?;
                let known = self.albums.lock();
                let named = saved
                    .iter()
                    .chain(known.values())
                    .filter(|album| album.name == name);
                items.extend(named.map(|found| album(&found.id, found.name.clone())));
            }
            Some(Folder::Artist(name)) => {
                let id = self.artist_id(&name).await?;
                items.extend(id.map(|id| artist(&id, name.into_owned())));
            }
            Some(Folder::Release(id) | Folder::ArtistAlbum { id: Some(id), .. }) => {
                items.extend([album(id, self.album(id).await?.name)]);
            }
            None if path.starts_with("spotify:track:") => {
                let song = self.resolve(path).await?.into_iter().next();
                let song = song.context("track not found")?;
                items.extend(song.album_id.map(|id| album(&id, song.album)));
                let artists = song.artist_refs.into_iter();
                items.extend(artists.filter_map(|credit| Some(artist(&credit.id?, credit.name))));
            }
            _ => {}
        }
        // Only load the parts of the library that these can be in.
        let any = |prefix: &str| items.keys().any(|uri| uri.starts_with(prefix));
        let mut saved = HashSet::new();
        if any("spotify:album:") {
            saved.extend(self.saved_albums().await?.iter().map(Album::uri));
        }
        if any("spotify:artist:") {
            let artists = self.artists().await?.into_iter();
            saved.extend(artists.map(|artist| format!("spotify:artist:{}", artist.id)));
        }
        let items = items.into_iter();
        Ok(items
            .map(|(uri, name)| LibraryItem {
                saved: saved.contains(&uri),
                uri,
                name,
            })
            .collect())
    }
}
