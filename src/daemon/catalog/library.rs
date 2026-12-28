//! What the user saved on Spotify, and changing it.
use super::{
    Catalog, Folder, SelectionKind, TrackInfo, artist_albums, check_id, views::KnownAlbum,
};
use crate::{
    model::LibraryItem,
    spotify::{
        CollectionEdit, CollectionKind, NOT_LIKABLE,
        reads::{AlbumById, FollowedArtists, PAGE_SIZE, Resource, SavedAlbums, SongList, Tracks},
        records::{Album, Profile},
    },
};
use anyhow::{Context, Result, ensure};
use futures::{StreamExt, TryStreamExt, stream};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

impl Catalog {
    pub async fn liked(self: &Arc<Self>) -> Result<Vec<TrackInfo>> {
        Ok(self.songs(&SongList::Liked).await?.as_ref().clone())
    }
    pub async fn recent(&self) -> Vec<TrackInfo> {
        self.remember(self.account.recent()).await
    }
    pub async fn saved_albums(self: &Arc<Self>) -> Result<Vec<Album>> {
        let albums = self.all(SavedAlbums).await?;
        let dates = albums
            .iter()
            .filter_map(|album| Some((album.uri(), album.added_at?)));
        self.views.set_added("spotify:album:", dates).await;
        self.keep_albums(&albums).await;
        Ok(albums)
    }
    pub(super) async fn saved_albums_by(self: &Arc<Self>, artist: &str) -> Result<Vec<Album>> {
        let mut albums = self.saved_albums().await?;
        albums.retain(|album| album.artists.iter().any(|credit| credit.name == artist));
        Ok(albums)
    }
    /// The artists that the user follows, by name.
    pub async fn artists(self: &Arc<Self>) -> Result<Vec<Profile>> {
        let mut artists = self.all(FollowedArtists).await?;
        // Pages can overlap if the list changed between them.
        let mut known = HashSet::new();
        artists.retain(|artist| known.insert(artist.id.clone()));
        artists.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(artists)
    }

    pub async fn album_tracks(self: &Arc<Self>, id: &str) -> Result<Vec<TrackInfo>> {
        let known = |album: &mut KnownAlbum| album.track_uris.clone();
        let uris = self
            .views
            .albums
            .lock()
            .await
            .get(&id.to_owned())
            .map(known);
        let uris = match uris {
            Some(uris) => uris,
            None => self.read(&AlbumById(id.to_owned())).await?.track_uris,
        };
        self.album_songs(&uris).await
    }
    pub(super) async fn songs_on(self: &Arc<Self>, albums: Vec<Album>) -> Result<Vec<TrackInfo>> {
        let uris: Vec<_> = albums
            .into_iter()
            .flat_map(|album| album.track_uris)
            .collect();
        self.album_songs(&uris).await
    }
    /// Songs by URI, with the date when they or their album were added.
    async fn album_songs(self: &Arc<Self>, uris: &[String]) -> Result<Vec<TrackInfo>> {
        let mut songs: HashMap<&str, TrackInfo> = {
            let known = self.tracks.lock().await;
            let known = |uri| Some((String::as_str(uri), known.get(uri)?));
            uris.iter().filter_map(known).collect()
        };
        let mut requested = HashSet::new();
        let missing: Vec<_> = uris
            .iter()
            .filter(|uri| !songs.contains_key(uri.as_str()) && requested.insert(uri.as_str()))
            .filter_map(|uri| uri.strip_prefix("spotify:track:"))
            .map(str::to_owned)
            .collect();
        let replies: Vec<_> = stream::iter(missing.chunks(PAGE_SIZE).map(<[_]>::to_vec))
            .map(|ids| async move { self.read(&Tracks(ids)).await })
            .buffered(4)
            .try_collect()
            .await?;
        let mut found: HashMap<_, _> = self
            .remember(replies.concat())
            .await
            .into_iter()
            .filter_map(|track| Some((track.uri.clone()?, track)))
            .collect();
        for uri in uris {
            if let Some(track) = found.remove(uri) {
                songs.insert(uri, track);
            }
        }
        // The dates of known songs can be from a playlist, which does not count.
        let added = self.views.added.lock().await;
        let with_date = |uri: &String| {
            let mut track = songs.get(uri.as_str())?.clone();
            let album = track.album_id.as_ref();
            let album = album.and_then(|id| added.get(&format!("spotify:album:{id}")));
            track.added_at = added.get(uri).into_iter().chain(album).min().copied();
            Some(track)
        };
        Ok(uris.iter().filter_map(with_date).collect())
    }

    /// Returns how many songs were added and removed.
    pub async fn edit_liked(
        self: &Arc<Self>,
        uris: &[String],
        edit: CollectionEdit,
    ) -> Result<(usize, usize)> {
        ensure!(!uris.is_empty(), "No songs selected");
        ensure!(
            uris.iter().all(|uri| uri.starts_with("spotify:track:")),
            NOT_LIKABLE
        );
        let result = self.account.edit_liked(uris, edit).await;
        let resource = Resource::Songs(SongList::Liked);
        let (added, removed) = self.or_expire(&resource, result).await?;
        if added + removed > 0 {
            let removed = if removed > 0 { uris } else { &[] };
            self.library_edited(&resource, removed).await?;
        }
        Ok((added, removed))
    }
    /// Save or remove an album or artist. Returns how many entries changed.
    pub async fn update_saved_item(
        self: &Arc<Self>,
        uri: &str,
        edit: CollectionEdit,
    ) -> Result<usize> {
        let resource = match CollectionKind::of_saved(uri)? {
            CollectionKind::Artist => Resource::FollowedArtists,
            _ => Resource::SavedAlbums,
        };
        let result = self.account.update_saved(uri, edit).await;
        let count = self.or_expire(&resource, result).await?;
        if count > 0 {
            let uri = [uri.to_owned()];
            let removed = if edit == CollectionEdit::Remove {
                &uri[..]
            } else {
                &[]
            };
            self.library_edited(&resource, removed).await?;
        }
        Ok(count)
    }
    async fn or_expire<T>(&self, resource: &Resource, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.expire(resource).await;
        }
        result
    }
    pub(super) async fn library_edited(
        &self,
        resource: &Resource,
        removed: &[String],
    ) -> Result<()> {
        self.forget(resource).await.context(
            "the change was saved, but rspc could not remove its old copy of the library",
        )?;
        let mut dates = self.views.added.lock().await;
        for uri in removed {
            dates.remove(uri);
        }
        drop(dates);
        self.content_changed();
        self.views.tags.clear().await;
        Ok(())
    }

    /// The albums and artists that belong to a selection, and whether they are
    /// saved.
    pub async fn library_items(
        self: &Arc<Self>,
        kind: SelectionKind,
        value: &str,
    ) -> Result<Vec<LibraryItem>> {
        let items: BTreeMap<String, String> = match kind {
            SelectionKind::Track if value.starts_with("spotify:track:") => {
                self.credits_of(value).await?
            }
            SelectionKind::Album => self.albums_named(value).await?,
            SelectionKind::Artist | SelectionKind::AlbumArtist => {
                let id = self.artist_id(value).await?;
                let uri = id.map(|id| format!("spotify:artist:{id}"));
                uri.into_iter().map(|uri| (uri, value.to_owned())).collect()
            }
            SelectionKind::Path => {
                let (kind, name) = match Folder::parse(value)? {
                    Some(Folder::Album(name)) => (SelectionKind::Album, name),
                    Some(Folder::Artist(name)) => (SelectionKind::Artist, name),
                    _ => {
                        let item = self.item_at(value).await?;
                        return self.with_state(item.into_iter().collect()).await;
                    }
                };
                return Box::pin(self.library_items(kind, &name)).await;
            }
            SelectionKind::Track | SelectionKind::Playlist => BTreeMap::new(),
        };
        self.with_state(items).await
    }
    async fn albums_named(self: &Arc<Self>, name: &str) -> Result<BTreeMap<String, String>> {
        let saved = self.saved_albums().await?;
        let known = self.views.albums.lock().await;
        let known = known.iter().map(|(id, album)| (id, &album.name));
        let albums = saved.iter().map(|album| (&album.id, &album.name));
        let named = albums.chain(known).filter(|(_, album)| *album == name);
        Ok(named
            .map(|(id, name)| (format!("spotify:album:{id}"), name.clone()))
            .collect())
    }
    /// The album and artists of a song.
    async fn credits_of(self: &Arc<Self>, uri: &str) -> Result<BTreeMap<String, String>> {
        let mut items = BTreeMap::new();
        for track in self.resolve(uri).await? {
            if track.is_local {
                continue;
            }
            if let Some(id) = track.album_id
                && !track.album.is_empty()
            {
                items.insert(format!("spotify:album:{id}"), track.album);
            }
            for artist in track.artist_refs {
                if let Some(id) = artist.id {
                    items.insert(format!("spotify:artist:{id}"), artist.name);
                }
            }
        }
        Ok(items)
    }
    /// The URI and name of the album or artist with this URI or path.
    async fn item_at(self: &Arc<Self>, path: &str) -> Result<Option<(String, String)>> {
        let folder = Folder::parse(path)?;
        let album = match &folder {
            Some(Folder::Release(id)) => Some(*id),
            Some(Folder::ArtistAlbum(uri)) => artist_albums::spotify_id(uri),
            _ => path.strip_prefix("spotify:album:"),
        };
        if let Some(id) = album {
            let name = self.album_name(id).await?;
            return Ok(Some((format!("spotify:album:{id}"), name)));
        }
        let Some(id) = path.strip_prefix("spotify:artist:") else {
            return Ok(None);
        };
        let followed = self.artists().await?;
        let followed = followed.into_iter().find(|artist| artist.id == id);
        let name = match followed {
            Some(artist) => Some(artist.name),
            None => {
                let tracks = self.tracks.lock().await;
                let credit = tracks
                    .artists()
                    .find(|artist| artist.id.as_deref() == Some(id));
                credit.map(|artist| artist.name.clone())
            }
        };
        Ok(name.map(|name| (path.to_owned(), name)))
    }
    async fn album_name(self: &Arc<Self>, id: &str) -> Result<String> {
        check_id(id)?;
        let known = |album: &mut KnownAlbum| album.name.clone();
        let name = self
            .views
            .albums
            .lock()
            .await
            .get(&id.to_owned())
            .map(known);
        match name {
            Some(name) => Ok(name),
            None => Ok(self.read(&AlbumById(id.to_owned())).await?.name),
        }
    }
    /// Only loads the parts of the library that these items could be in.
    async fn with_state(
        self: &Arc<Self>,
        items: BTreeMap<String, String>,
    ) -> Result<Vec<LibraryItem>> {
        let any = |prefix: &str| items.keys().any(|uri| uri.starts_with(prefix));
        let albums = async {
            if any("spotify:album:") {
                self.saved_albums().await
            } else {
                Ok(Vec::new())
            }
        };
        let artists = async {
            if any("spotify:artist:") {
                self.artists().await
            } else {
                Ok(Vec::new())
            }
        };
        let (albums, artists) = tokio::try_join!(albums, artists)?;
        let artists = artists
            .iter()
            .map(|artist| format!("spotify:artist:{}", artist.id));
        let saved: HashSet<_> = albums.iter().map(Album::uri).chain(artists).collect();
        Ok(items
            .into_iter()
            .map(|(uri, name)| LibraryItem {
                saved: saved.contains(&uri),
                uri,
                name,
            })
            .collect())
    }
}
