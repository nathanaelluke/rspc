//! The releases of an artist, page by page and without their songs.
use super::{Catalog, TrackInfo, check_id};
use crate::{
    model::{ArtistAlbum, ArtistAlbumPage, ArtistRef},
    spotify::{
        reads::{PAGE_SIZE, Resource},
        records::{Album, Page},
    },
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};
use url::form_urlencoded::Serializer;

pub(super) const ARTIST_ALBUM: &str = "rspc://artist-album/";

impl Catalog {
    /// Spotify's part of a page, and how many releases there are.
    pub(super) async fn spotify_releases(
        self: &Arc<Self>,
        artist: &str,
        offset: usize,
    ) -> Result<(ArtistAlbumPage, usize)> {
        let Some(id) = self.artist_id(artist).await? else {
            return Ok(Default::default());
        };
        let page: Page<Album> = self.read(&Resource::ArtistAlbums(id), offset).await?;
        self.keep_albums(&page.items);
        let query = Serializer::new(String::new())
            .append_pair("artist", artist)
            .finish();
        let albums = page.items.into_iter().map(|album| ArtistAlbum {
            uri: format!("{ARTIST_ALBUM}spotify/{}?{query}", album.id),
            name: album.name,
            date: album.release_date,
            original_date: String::new(),
        });
        let next = offset + PAGE_SIZE;
        let page_of_albums = ArtistAlbumPage {
            albums: albums.collect(),
            next: (next < page.total).then_some(next),
        };
        Ok((page_of_albums, page.total))
    }

    pub async fn artist_album_page(
        self: &Arc<Self>,
        artist: &str,
        offset: usize,
    ) -> Result<ArtistAlbumPage> {
        ensure!(
            offset.is_multiple_of(PAGE_SIZE),
            "this artist has no more releases"
        );
        let spotify = self.spotify_releases(artist, offset);
        if offset > 0 {
            return Ok(spotify.await?.0);
        }
        // The first page has all local albums.
        let (spotify, local) = tokio::join!(spotify, self.local_releases(artist));
        let mut page = match spotify {
            Err(error) if !local.is_empty() => {
                self.report_partial(&error);
                ArtistAlbumPage::default()
            }
            page => page?.0,
        };
        page.albums.extend(local);
        Ok(page)
    }
    pub(super) async fn local_releases(&self, artist: &str) -> Vec<ArtistAlbum> {
        let mut albums = BTreeMap::new();
        for song in self.local.all().await.unwrap_or_default().iter() {
            if !song.artists.iter().any(|name| name == artist) {
                continue;
            }
            let date = song.release_date.as_deref().unwrap_or_default();
            let original = original_date(song);
            albums
                .entry((song.album.clone(), date.to_owned(), original.to_owned()))
                .or_insert_with(|| {
                    let query = Serializer::new(String::new())
                        .append_pair("artist", artist)
                        .append_pair("album", &song.album)
                        .append_pair("date", date)
                        .append_pair("original", original)
                        .finish();
                    ArtistAlbum {
                        uri: format!("{ARTIST_ALBUM}local?{query}"),
                        name: song.album.clone(),
                        date: date.to_owned(),
                        original_date: original.to_owned(),
                    }
                });
        }
        albums.into_values().collect()
    }
    /// The artist's songs on an album from a page.
    pub(super) async fn artist_album_tracks(
        self: &Arc<Self>,
        id: Option<&str>,
        query: &str,
    ) -> Result<Vec<TrackInfo>> {
        let query: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
        let value = |name: &str| query.get(name).map_or("", |value| value.as_ref());
        let mut songs = match id {
            Some(id) => self.album_tracks(id).await?,
            None => {
                let mut songs = self.local.all().await?.as_ref().clone();
                songs.retain(|song| {
                    song.album == value("album")
                        && song.release_date.as_deref().unwrap_or_default() == value("date")
                        && original_date(song) == value("original")
                });
                songs
            }
        };
        songs.retain(|song| song.artists.iter().any(|name| name == value("artist")));
        Ok(songs)
    }

    /// A song with the IDs of its album and artists, which songs from an older
    /// queue can lack.
    async fn song_with_credits(self: &Arc<Self>, id: &str) -> Result<TrackInfo> {
        check_id(id)?;
        if let Some(song) = self.known(&format!("spotify:track:{id}"))
            && song.album_id.is_some()
            && song.artist_refs.iter().any(|artist| artist.id.is_some())
        {
            return Ok(song);
        }
        self.request_song(id).await
    }
    pub(super) async fn request_song(self: &Arc<Self>, id: &str) -> Result<TrackInfo> {
        check_id(id)?;
        let found = self.read(&Resource::Tracks(vec![id.to_owned()]), 0).await?;
        self.remember(found).pop().context("track not found")
    }
    pub(super) async fn album_of_song(self: &Arc<Self>, song: &str) -> Result<Vec<TrackInfo>> {
        let song = self.song_with_credits(song).await?;
        self.album_tracks(&song.album_id.context("this song has no album")?)
            .await
    }
    /// Everything by an artist who is credited on this song.
    pub(super) async fn releases_of(
        self: &Arc<Self>,
        song: &str,
        name: &str,
    ) -> Result<Vec<Album>> {
        let find = |credits: &[ArtistRef]| {
            let mut credits = credits
                .iter()
                .filter(|credit| credit.name.eq_ignore_ascii_case(name));
            credits.find_map(|credit| credit.id.clone())
        };
        let song = self.song_with_credits(song).await?;
        let id = match (find(&song.artist_refs), song.album_id) {
            (None, Some(album)) => {
                let album: Album = self.read(&Resource::Album(album), 0).await?;
                find(&album.artists)
            }
            (id, _) => id,
        };
        let id = id.context("this song does not name that artist")?;
        let mut albums: Vec<Album> = self.all(&Resource::ArtistAlbums(id)).await?;
        let mut seen = HashSet::new();
        albums.retain(|album| seen.insert(album.id.clone()));
        self.keep_albums(&albums);
        Ok(albums)
    }
}

fn original_date(song: &TrackInfo) -> &str {
    song.tag("OriginalDate").next().unwrap_or_default()
}
