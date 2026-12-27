//! The releases of an artist, page by page and without their songs.
use super::{
    Catalog, TrackInfo,
    views::{Gate, KnownAlbum, Prepared},
};
use crate::{
    model::{ArtistAlbum, ArtistAlbumPage},
    spotify::{
        reads::{ArtistAlbums, PAGE_SIZE, PageOf},
        records::Album,
    },
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, HashMap, btree_map::Entry},
    sync::{Arc, atomic::Ordering},
};

const MAX_ALBUMS: usize = 100_000;

#[derive(Clone, Default)]
pub(super) struct ArtistPage {
    /// The artist's ID.
    pub(super) id: String,
    albums: Vec<ArtistAlbum>,
    pub(super) album_ids: Vec<String>,
    /// Where the next page starts.
    pub(super) next: Option<usize>,
    total: usize,
}

impl Catalog {
    async fn prepared_artist_page(&self, key: &(String, usize)) -> Option<ArtistPage> {
        let mut pages = self.views.artist_pages.lock().await;
        let page = pages.get(key).filter(|page| page.is_fresh())?;
        Some(page.value.clone())
    }

    pub(super) async fn spotify_artist_page(
        self: &Arc<Self>,
        name: &str,
        offset: usize,
    ) -> Result<ArtistPage> {
        let key = (name.to_owned(), offset);
        if let Some(page) = self.prepared_artist_page(&key).await {
            return Ok(page);
        }
        let Some(id) = self.artist_id(name).await? else {
            return Ok(ArtistPage::default());
        };
        let version = self.views.artists_version.load(Ordering::Relaxed);
        let list = ArtistAlbums(id.clone());
        let reply = self.read(&PageOf { list, offset }).await?;
        // This starts after the request, so that a cached page never waits for a
        // refresh in the background.
        let gate = self.gates.get(Gate::ArtistPage(name.into(), offset)).await;
        let _guard = gate.lock().await;
        if let Some(page) = self.prepared_artist_page(&key).await {
            return Ok(page);
        }
        let next = offset + PAGE_SIZE;
        let page = ArtistPage {
            id,
            albums: reply
                .items
                .iter()
                .map(|album| summary(name, album))
                .collect(),
            album_ids: reply.items.iter().map(|album| album.id.clone()).collect(),
            next: (next < reply.total).then_some(next),
            total: reply.total,
        };
        self.know_albums(reply.items).await;
        let mut pages = self.views.artist_pages.lock().await;
        if version == self.views.artists_version.load(Ordering::Relaxed) {
            pages.insert(key, Prepared::new(page.clone()), 1);
        }
        Ok(page)
    }
    pub(super) async fn know_albums(&self, albums: Vec<Album>) {
        let mut known = self.views.albums.lock().await;
        known.extend(albums.into_iter().map(|album| {
            let songs = KnownAlbum {
                name: album.name,
                track_uris: album.track_uris,
            };
            (album.id, songs)
        }));
    }

    pub async fn artist_album_page(
        self: &Arc<Self>,
        name: &str,
        offset: usize,
    ) -> Result<ArtistAlbumPage> {
        ensure!(
            offset.is_multiple_of(PAGE_SIZE) && offset < MAX_ALBUMS,
            "this artist has no more releases"
        );
        let local = async {
            // The first page has all local albums.
            if offset == 0 {
                self.local_artist_albums(name).await
            } else {
                Ok(Vec::new())
            }
        };
        let (spotify, local) = tokio::join!(self.spotify_artist_page(name, offset), local);
        let local = local.unwrap_or_default();
        let count = local.len();
        match spotify {
            Ok(page) => Ok(ArtistAlbumPage {
                albums: page.albums.into_iter().chain(local).collect(),
                next: page.next,
                total: Some(page.total + count),
            }),
            Err(error) if count > 0 => {
                self.report_partial(&error);
                Ok(ArtistAlbumPage {
                    albums: local,
                    ..ArtistAlbumPage::default()
                })
            }
            Err(error) => Err(error),
        }
    }
    async fn local_artist_albums(&self, name: &str) -> Result<Vec<ArtistAlbum>> {
        let mut albums = BTreeMap::new();
        for track in self.local.all().await?.iter() {
            if !track.artists.iter().any(|artist| artist == name) {
                continue;
            }
            let date = track.release_date.clone().unwrap_or_default();
            let original_date = original_date(track).to_owned();
            let key = (track.album.clone(), date.clone(), original_date.clone());
            let Entry::Vacant(album) = albums.entry(key) else {
                continue;
            };
            let mut uri = url::Url::parse("rspc://artist-album/local")?;
            uri.query_pairs_mut()
                .append_pair("artist", name)
                .append_pair("album", &track.album)
                .append_pair("date", &date)
                .append_pair("original", &original_date);
            album.insert(ArtistAlbum {
                uri: uri.into(),
                name: track.album.clone(),
                date,
                original_date,
            });
        }
        Ok(albums.into_values().collect())
    }

    /// The artist's songs on the album with this URI, which came from a page.
    pub(super) async fn artist_album_tracks(self: &Arc<Self>, uri: &str) -> Result<Vec<TrackInfo>> {
        let uri = url::Url::parse(uri)?;
        let query: HashMap<_, _> = uri.query_pairs().collect();
        let artist = query.get("artist").context("unknown album")?;
        let mut tracks = if let Some(id) = uri.path().strip_prefix("/spotify/") {
            super::check_id(id)?;
            self.album_tracks(id).await?
        } else if uri.path() == "/local" {
            let album = query.get("album").context("unknown album")?;
            let date = query.get("date").map_or("", |date| date.as_ref());
            let original = query.get("original");
            let mut tracks = self.local.all().await?.as_ref().clone();
            tracks.retain(|track| {
                track.album == album.as_ref()
                    && track.release_date.as_deref().unwrap_or_default() == date
                    && original.is_none_or(|original| original_date(track) == original)
            });
            tracks
        } else {
            bail!("unknown album")
        };
        tracks.retain(|track| track.artists.iter().any(|name| name == artist.as_ref()));
        Ok(tracks)
    }
}

fn original_date(track: &TrackInfo) -> &str {
    track.tag("OriginalDate").next().unwrap_or_default()
}

fn summary(artist: &str, album: &Album) -> ArtistAlbum {
    let mut uri = url::Url::parse("rspc://artist-album/").expect("static album URI");
    uri.set_path(&format!("/spotify/{}", album.id));
    uri.query_pairs_mut().append_pair("artist", artist);
    ArtistAlbum {
        uri: uri.into(),
        name: album.name.clone(),
        date: album.release_date.clone(),
        original_date: String::new(),
    }
}
