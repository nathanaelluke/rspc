//! Finding songs and tags on Spotify and in MPD's library.
use super::{Catalog, TrackInfo, filter};
use crate::spotify::reads::{ArtistAlbums, Search, SearchFor};
use anyhow::{Result, bail};
use filter::Predicate;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

/// Spotify's reported and MPD's measured length of a song can differ this much.
const SAME_LENGTH_MS: u64 = 2000;
const MAX_MATCHES: usize = 50;

impl Catalog {
    /// The songs whose tag has exactly this value.
    pub(super) async fn find_tag(
        self: &Arc<Self>,
        tag: &str,
        value: &str,
    ) -> Result<Vec<TrackInfo>> {
        self.find(&[Predicate::exact(tag, value)], false).await
    }
    pub async fn find(
        self: &Arc<Self>,
        filters: &[Predicate],
        search: bool,
    ) -> Result<Vec<TrackInfo>> {
        let (spotify, local) = tokio::join!(self.spotify_find(filters, search), self.local.all());
        let spotify = match spotify {
            Err(error) if local.is_ok() => {
                self.report_partial(&error);
                Vec::new()
            }
            songs => songs?,
        };
        let local = local.unwrap_or_default();
        let matching = local.iter().filter(|song| filter::matches(song, filters));
        Ok(self.remember(prefer_local(spotify, matching.cloned().collect())))
    }
    pub(super) async fn spotify_find(
        self: &Arc<Self>,
        filters: &[Predicate],
        search: bool,
    ) -> Result<Vec<TrackInfo>> {
        let mut songs = if search {
            self.search_songs(filters).await?
        } else {
            self.library_songs(filters).await?
        };
        songs.retain(|song| filter::matches(song, filters));
        Ok(self.remember(songs))
    }
    async fn search_songs(self: &Arc<Self>, filters: &[Predicate]) -> Result<Vec<TrackInfo>> {
        let word = |filter: &Predicate| {
            let field = match filter.tag.as_str() {
                "artist" | "albumartist" => "artist",
                "album" => "album",
                "title" => "track",
                _ => return filter.value.clone(),
            };
            if filter.value.contains(char::is_whitespace) {
                format!("{field}:\"{}\"", filter.value.replace('"', ""))
            } else {
                format!("{field}:{}", filter.value)
            }
        };
        let words = filters.iter().filter(|filter| !filter.is_negated).map(word);
        let search = Search {
            text: words.collect::<Vec<_>>().join(" "),
            kind: SearchFor::Tracks,
            limit: MAX_MATCHES,
        };
        let error = match self.read(&search).await {
            Ok(found) => return Ok(found.tracks),
            Err(error) => error,
        };
        let mut known: Vec<_> = {
            let known = self.tracks.lock();
            let songs = known
                .values()
                .filter(|song| !song.is_local && song.is_playable);
            songs
                .filter(|song| filter::matches(song, filters))
                .cloned()
                .collect()
        };
        if known.is_empty() {
            return Err(error);
        }
        // Sorted, so that the results keep their order while the user types.
        known.sort_by(|a, b| (&a.name, &a.uri).cmp(&(&b.name, &b.uri)));
        known.truncate(MAX_MATCHES);
        let notice = format!("{error}; only searching songs that are already loaded");
        *self.notice.lock() = Some(notice);
        Ok(known)
    }
    /// Songs that can match, from the smallest part of the library that has all
    /// of them.
    async fn library_songs(self: &Arc<Self>, filters: &[Predicate]) -> Result<Vec<TrackInfo>> {
        let exact = |tag: &str| {
            let filter = filters
                .iter()
                .find(|filter| filter.tag == tag && filter.is_exact);
            filter.map(|filter| filter.value.as_str())
        };
        let (artist, album) = (exact("artist"), exact("album"));
        let mut albums = if let Some(artist) = artist {
            let Some(id) = self.artist_id(artist).await? else {
                return Ok(Vec::new());
            };
            self.all(ArtistAlbums(id)).await?
        } else if album.is_some() || exact("albumartist").is_some() {
            self.saved_albums().await?
        } else {
            return self.liked().await;
        };
        albums.retain(|found| album.is_none_or(|name| found.name == name));
        if let Some(artist) = exact("albumartist") {
            albums.retain(|album| album.artists.iter().any(|credit| credit.name == artist));
        }
        self.songs_on(albums).await
    }

    /// The songs on every saved album.
    pub(super) async fn saved_songs(self: &Arc<Self>) -> Result<Vec<TrackInfo>> {
        self.songs_on(self.saved_albums().await?).await
    }
    /// Add all local songs.
    pub(super) async fn with_local(
        &self,
        spotify: Result<Vec<TrackInfo>>,
    ) -> Result<Vec<TrackInfo>> {
        let local = self.local.all().await;
        let spotify = match spotify {
            Err(error) if local.is_ok() => {
                self.report_partial(&error);
                Vec::new()
            }
            songs => songs?,
        };
        Ok(prefer_local(
            spotify,
            local.unwrap_or_default().as_ref().clone(),
        ))
    }

    /// The names of all artists or albums in the library.
    pub async fn tags(self: &Arc<Self>, tag: &str) -> Result<Vec<String>> {
        let spotify = async {
            Ok(match tag {
                "Artist" => self
                    .artists()
                    .await?
                    .into_iter()
                    .map(|artist| artist.name)
                    .collect(),
                "Album" => self
                    .saved_albums()
                    .await?
                    .into_iter()
                    .map(|album| album.name)
                    .collect(),
                _ => bail!("rspc only lists artists and albums"),
            })
        };
        let (spotify, local) = tokio::join!(spotify, self.local.all());
        let mut values: BTreeSet<String> = match spotify {
            Err(error) if local.is_ok() => {
                self.report_partial(&error);
                BTreeSet::new()
            }
            values => values?,
        };
        for song in local.unwrap_or_default().iter() {
            if tag == "Album" {
                values.insert(song.album.clone());
            } else {
                values.extend(song.artists.iter().cloned());
            }
        }
        Ok(values.into_iter().collect())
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
pub(super) fn prefer_local(spotify: Vec<TrackInfo>, local: Vec<TrackInfo>) -> Vec<TrackInfo> {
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
        if track.is_local
            && track.is_playable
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
