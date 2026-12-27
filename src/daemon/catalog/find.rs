//! Finding songs and tags on Spotify and in MPD's library.
use super::{Catalog, TrackInfo, filter};
use crate::spotify::reads::{Search, SearchFor};
use anyhow::Result;
use filter::Predicate;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

/// Spotify's reported and MPD's measured length of a song can differ this much.
const SAME_LENGTH_MS: u64 = 2000;

pub(super) fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}
fn is_uri(filter: &Predicate) -> bool {
    matches!(filter.tag.as_str(), "file" | "filename") && filter.op == "=="
}

impl Catalog {
    pub async fn find(self: &Arc<Self>, query: &str, search: bool) -> Result<Vec<TrackInfo>> {
        self.find_filtered(&filter::parse(query)?, search).await
    }
    /// The songs whose tag has exactly this value.
    pub(super) async fn find_tag(
        self: &Arc<Self>,
        tag: &str,
        value: &str,
    ) -> Result<Vec<TrackInfo>> {
        self.find(&format!("({tag} == {})", quoted(value)), false)
            .await
    }

    pub async fn find_filtered(
        self: &Arc<Self>,
        filters: &[Predicate],
        search: bool,
    ) -> Result<Vec<TrackInfo>> {
        let local_uri = |filter: &&Predicate| is_uri(filter) && filter.value.starts_with("mpd:");
        if let Some(uri) = filters.iter().find(local_uri) {
            let cached = self.tracks.lock().await.get(&uri.value);
            let mut tracks = match cached {
                Some(track) => vec![track],
                None => self.local.resolve(&uri.value).await?,
            };
            tracks.retain(|track| filter::matches(track, filters, search));
            return Ok(tracks);
        }
        let (spotify, local) = tokio::join!(self.spotify_find(filters, search), self.local.all());
        let spotify = match spotify {
            Err(error) if local.is_ok() => {
                self.report_partial(&error);
                Vec::new()
            }
            spotify => spotify?,
        };
        let local = local.unwrap_or_default();
        let matching = local
            .iter()
            .filter(|track| filter::matches(track, filters, search));
        let tracks = prefer_local_tracks(spotify, matching.cloned().collect());
        Ok(self.remember(tracks).await)
    }

    pub(super) async fn spotify_find(
        self: &Arc<Self>,
        filters: &[Predicate],
        search: bool,
    ) -> Result<Vec<TrackInfo>> {
        let mut tracks = if search {
            self.search_songs(filters).await?
        } else {
            self.library_songs(filters).await?
        };
        tracks.retain(|track| filter::matches(track, filters, search));
        Ok(self.remember(tracks).await)
    }
    async fn search_songs(self: &Arc<Self>, filters: &[Predicate]) -> Result<Vec<TrackInfo>> {
        let words = filters.iter().map(|filter| match filter.tag.as_str() {
            "artist" | "albumartist" => format!("artist:{}", filter.value),
            "album" => format!("album:{}", filter.value),
            "title" => format!("track:{}", filter.value),
            _ => filter.value.clone(),
        });
        let search = Search {
            text: words.collect::<Vec<_>>().join(" "),
            kind: SearchFor::Tracks,
            limit: 50,
        };
        match self.read(&search).await {
            Ok(found) => Ok(found.tracks),
            Err(error) => {
                let tracks = self.cached_matches(filters).await?;
                if tracks.is_empty() {
                    return Err(error);
                }
                let notice = format!("{error}; only searching songs that are already loaded");
                *self.notice.lock() = Some(notice);
                Ok(tracks)
            }
        }
    }
    /// Songs that can match, from the smallest part of the library that has all
    /// of them.
    async fn library_songs(self: &Arc<Self>, filters: &[Predicate]) -> Result<Vec<TrackInfo>> {
        let exact = |tag: &str| {
            let filter = filters.iter().find(|f| f.tag == tag && f.op == "==");
            filter.map(|filter| filter.value.as_str())
        };
        if let Some(uri) = filters.iter().find(|filter| is_uri(filter)) {
            return self
                .song(&uri.value)
                .await
                .map(|song| song.into_iter().collect());
        }
        let album = exact("album");
        let mut albums = match (exact("artist"), exact("albumartist")) {
            (Some(artist), None) => {
                return match album {
                    Some(album) => self.artist_release_tracks(artist, album).await,
                    None => Ok(self.artist_tracks(artist).await?.as_ref().clone()),
                };
            }
            (_, Some(artist)) => self.saved_albums_by(artist).await?,
            (None, None) if album.is_some() => self.saved_albums().await?,
            (None, None) => return self.liked().await,
        };
        albums.retain(|found| album.is_none_or(|name| found.name == name));
        self.songs_on(albums).await
    }

    pub async fn tags(self: &Arc<Self>, tag: &str, query: &str) -> Result<Vec<String>> {
        let filters = filter::parse(query)?;
        let (spotify, local) = tokio::join!(self.spotify_tags(tag, query), self.local.all());
        let spotify = match spotify {
            Err(error) if local.is_ok() => {
                self.report_partial(&error);
                Vec::new()
            }
            spotify => spotify?,
        };
        let mut values: BTreeSet<_> = spotify.into_iter().collect();
        for track in local.unwrap_or_default().iter() {
            if filter::matches(track, &filters, false) {
                values.extend(filter::values(track, tag));
            }
        }
        Ok(values.into_iter().collect())
    }
    pub(super) async fn spotify_tags(
        self: &Arc<Self>,
        tag: &str,
        query: &str,
    ) -> Result<Vec<String>> {
        let key = (tag.to_owned(), query.to_owned());
        let cached = self.views.tags.lock().await.get(&key).cloned();
        if let Some(values) = super::views::recent(cached.as_ref()) {
            return Ok(values);
        }
        let state = || {
            let revision = self.content_revision.load(Ordering::Relaxed);
            (self.replies.generation(), revision)
        };
        let before = state();
        let values = self.collect_tags(tag, query).await?;
        let values: Vec<_> = values.into_iter().collect();
        let mut cache = self.views.tags.lock().await;
        // The library may have changed while its values were collected.
        if before == state() {
            cache.insert(key, (Instant::now(), values.clone()), 1);
        }
        Ok(values)
    }
    async fn collect_tags(self: &Arc<Self>, tag: &str, query: &str) -> Result<BTreeSet<String>> {
        let filters = filter::parse(query)?;
        let tag = tag.to_lowercase();
        // Only MPD has genres and others such as the composer.
        if !filter::SPOTIFY_TAGS.contains(&tag.as_str()) {
            return Ok(BTreeSet::new());
        }
        let albums = match (tag.as_str(), filters.as_slice()) {
            ("artist", []) => {
                let artists = self.artists().await?;
                return Ok(artists.into_iter().map(|artist| artist.name).collect());
            }
            ("albumartist", []) => {
                let artists = self.saved_albums().await?.into_iter();
                let artists = artists.flat_map(|album| album.artists);
                return Ok(artists.map(|artist| artist.name).collect());
            }
            ("album", []) => self.saved_albums().await?,
            ("album", [by]) if by.tag == "albumartist" && by.op == "==" => {
                self.saved_albums_by(&by.value).await?
            }
            _ => {
                let tracks = self.find(query, false).await?;
                let values = tracks.iter().flat_map(|track| filter::values(track, &tag));
                return Ok(values.collect());
            }
        };
        Ok(albums.into_iter().map(|album| album.name).collect())
    }
}

fn normalized(value: &str) -> String {
    let words: Vec<_> = value.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// The same recording on the same release, as far as the tags tell.
fn may_be_the_same(a: &TrackInfo, b: &TrackInfo) -> bool {
    let same = |a: u32, b: u32| a == 0 || b == 0 || a == b;
    a.duration_ms > 0
        && b.duration_ms > 0
        && a.duration_ms.abs_diff(b.duration_ms) <= SAME_LENGTH_MS
        && same(a.track_number, b.track_number)
        && same(a.disc_number, b.disc_number)
}

/// Replace songs on Spotify by the user's own files of them. Different releases,
/// recordings and files stay apart.
pub(super) fn prefer_local_tracks(
    spotify: Vec<TrackInfo>,
    local: Vec<TrackInfo>,
) -> Vec<TrackInfo> {
    if local.is_empty() {
        return spotify;
    }
    if spotify.is_empty() {
        return local;
    }
    fn key(track: &TrackInfo) -> Option<(String, String, Vec<String>)> {
        let names = track.artists.iter().map(|artist| normalized(artist));
        let mut artists: Vec<_> = names.filter(|artist| !artist.is_empty()).collect();
        artists.sort();
        artists.dedup();
        let (name, album) = (normalized(&track.name), normalized(&track.album));
        let complete = !name.is_empty() && !album.is_empty() && !artists.is_empty();
        complete.then_some((name, album, artists))
    }
    let mut copies = HashMap::<_, Vec<usize>>::new();
    for (index, track) in local.iter().enumerate() {
        let file = track
            .uri
            .as_deref()
            .is_some_and(|uri| uri.starts_with("mpd:"));
        if track.is_local
            && track.is_playable
            && file
            && let Some(key) = key(track)
        {
            copies.entry(key).or_default().push(index);
        }
    }
    let mut used = vec![false; local.len()];
    let mut merged = Vec::with_capacity(spotify.len() + local.len());
    for track in spotify {
        let same = key(&track).and_then(|key| copies.get(&key));
        let mut same = same.into_iter().flatten().copied();
        match same.find(|&index| may_be_the_same(&track, &local[index])) {
            Some(index) if used[index] => {}
            Some(index) => {
                used[index] = true;
                merged.push(local[index].clone());
            }
            None => merged.push(track),
        }
    }
    let rest = local.into_iter().zip(used).filter(|(_, used)| !used);
    merged.extend(rest.map(|(track, _)| track));
    merged
}
