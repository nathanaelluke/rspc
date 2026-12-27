//! Summaries of a selection, which save the interface from loading every song.
use super::{Catalog, Folder, TrackInfo, find::prefer_local_tracks};
use anyhow::Result;
use std::{collections::HashSet, sync::Arc};

/// Labels and values.
type Info = Vec<(String, String)>;

/// How a client names what is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::EnumString)]
#[strum(serialize_all = "lowercase")]
pub enum SelectionKind {
    Artist,
    AlbumArtist,
    Album,
    Playlist,
    /// A folder or URI.
    Path,
    /// The URI of a song.
    Track,
}

fn count(label: &str, kind: &str, total: usize) -> Info {
    vec![
        ("Selection".into(), label.into()),
        (kind.into(), total.to_string()),
    ]
}

fn songs<'a>(tracks: impl IntoIterator<Item = &'a TrackInfo>) -> Info {
    let mut artists = HashSet::new();
    let mut albums = HashSet::new();
    let mut genres = HashSet::new();
    let mut count = 0;
    let mut duration_ms = 0_u64;
    for track in tracks {
        count += 1;
        duration_ms = duration_ms.saturating_add(track.duration_ms);
        artists.extend(&track.artists);
        albums.insert(&track.album);
        genres.extend(&track.genres);
    }
    let seconds = duration_ms / 1000;
    let duration = if seconds >= 86400 {
        format!(
            "{}d {:02}:{:02}:{:02}",
            seconds / 86400,
            seconds / 3600 % 24,
            seconds / 60 % 60,
            seconds % 60
        )
    } else if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    };
    vec![
        ("Songs".into(), count.to_string()),
        ("Total duration".into(), duration),
        ("Artists".into(), artists.len().to_string()),
        ("Albums".into(), albums.len().to_string()),
        ("Genres".into(), genres.len().to_string()),
    ]
}

impl Catalog {
    pub async fn library_tracks(self: &Arc<Self>) -> Result<Vec<TrackInfo>> {
        let album_tracks = async { self.songs_on(self.saved_albums().await?).await };
        let (liked, albums, local) = tokio::join!(self.liked(), album_tracks, self.local.all());
        let mut tracks = match (liked, albums) {
            (Ok(mut liked), Ok(albums)) => {
                liked.extend(albums);
                liked
            }
            (Ok(tracks), Err(error)) | (Err(error), Ok(tracks)) => {
                self.report_partial(&error);
                tracks
            }
            (Err(error), Err(_)) if local.is_err() => return Err(error),
            (Err(error), Err(_)) => {
                self.report_partial(&error);
                Vec::new()
            }
        };
        let mut seen = HashSet::new();
        tracks.retain(|track| {
            track
                .uri
                .as_ref()
                .is_some_and(|uri| seen.insert(uri.clone()))
        });
        let local = local.unwrap_or_default();
        Ok(prefer_local_tracks(tracks, local.as_ref().clone()))
    }

    /// The songs on every album in the library.
    pub(super) async fn album_library(self: &Arc<Self>) -> Result<Vec<TrackInfo>> {
        let spotify = self.songs_on(self.saved_albums().await?).await?;
        let local = self.local.all().await.unwrap_or_default();
        Ok(prefer_local_tracks(spotify, local.as_ref().clone()))
    }

    pub async fn selection_info(
        self: &Arc<Self>,
        kind: SelectionKind,
        value: &str,
    ) -> Result<Info> {
        match kind {
            SelectionKind::Artist => self.artist_info(value).await,
            SelectionKind::AlbumArtist => Ok(songs(&self.find_tag("AlbumArtist", value).await?)),
            SelectionKind::Album => Ok(songs(&self.find_tag("Album", value).await?)),
            SelectionKind::Playlist => Ok(songs(&self.playlist_tracks(value).await?)),
            SelectionKind::Path | SelectionKind::Track => self.path_info(value).await,
        }
    }

    async fn path_info(self: &Arc<Self>, path: &str) -> Result<Info> {
        let Some(folder) = Folder::parse(path)? else {
            return Ok(songs(&self.resolve(path).await?));
        };
        if let Folder::Artist(name) = &folder {
            return self.artist_info(name).await;
        }
        let Some(kind) = folder.kind_of_folders() else {
            return Ok(songs(&self.resolve(path).await?));
        };
        let label = match &folder {
            Folder::ArtistOfSong { name, .. } => name,
            _ => path.rsplit('/').next().unwrap_or(path),
        };
        let total = Box::pin(self.open(&folder)).await?.directories.len();
        Ok(count(label, kind, total))
    }

    /// This never loads the songs of an artist, which can take many requests.
    async fn artist_info(self: &Arc<Self>, name: &str) -> Result<Info> {
        let first = self.artist_album_page(name, 0).await?;
        let total = match first.total {
            Some(total) => total,
            None => {
                let mut releases: HashSet<_> =
                    first.albums.into_iter().map(|album| album.uri).collect();
                let mut next = first.next;
                while let Some(offset) = next {
                    let page = self.artist_album_page(name, offset).await?;
                    releases.extend(page.albums.into_iter().map(|album| album.uri));
                    next = page.next.filter(|next| *next > offset);
                }
                releases.len()
            }
        };
        let mut info = count(name, "Releases", total);
        if let Some(artist) = self.views.artists.fresh(&name.to_owned()).await {
            let local = self.local.all().await.unwrap_or_default();
            let known = artist.songs.iter().chain(local.iter());
            info.extend(songs(
                known.filter(|track| track.artists.iter().any(|artist| artist == name)),
            ));
        }
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spotify::Account;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn summaries_cover_virtual_folders_and_curator_profiles() {
        let catalog = Arc::new(Catalog::new(Account::demo(), None));
        for (kind, value, key, expected) in [
            ("path", "Liked Songs", "Songs", "3"),
            ("path", "Recently Played", "Songs", "3"),
            ("path", "Playlists", "Playlists", "1"),
            ("path", "Albums", "Albums", "1"),
            ("path", "Artists", "Artists", "1"),
            ("path", "People", "People", "1"),
            (
                "path",
                "People/profile/demo-user/Example Curator",
                "Public playlists",
                "1",
            ),
            ("path", "People/playlist/demo1/Demo Mix", "Songs", "3"),
            ("playlist", "Demo Mix", "Songs", "3"),
            ("album", "Example Sessions", "Songs", "3"),
            ("albumartist", "The Example Ensemble", "Songs", "3"),
            ("artist", "The Example Ensemble", "Releases", "1"),
        ] {
            let info: BTreeMap<_, _> = catalog
                .selection_info(kind.parse().unwrap(), value)
                .await
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(
                info.get(key).map(String::as_str),
                Some(expected),
                "{kind}: {value}"
            );
        }
    }

    #[tokio::test]
    async fn recursive_selection_uses_virtual_paths() {
        let catalog = Arc::new(Catalog::new(Account::demo(), None));
        for path in [
            "Liked Songs",
            "Albums",
            "Artists",
            "Playlists",
            "People",
            "People/profile/demo-user/Example Curator",
        ] {
            assert_eq!(
                catalog.resolve_recursively(path).await.unwrap().len(),
                3,
                "{path}"
            );
        }
    }
}
