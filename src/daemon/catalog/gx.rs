//! The library as GX sees it, and access to its Spotify requests.
use super::{Catalog, TrackInfo};
use crate::{
    daemon::gx::song_key,
    spotify::reads::{Playlists, Search, SearchFor, SongList},
};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
};

/// The first year Spotify published a Top Songs playlist.
const FIRST_YEAR: i32 = 2016;

/// Library songs, grouped by how sure it is that the user knows them.
#[derive(Default)]
pub struct GxLibrary {
    pub liked: Vec<TrackInfo>,
    /// Saved albums, own playlists, recent plays and local files.
    pub saved: Vec<TrackInfo>,
    /// Playlists by other people. Their songs are not offered as new, but they do not
    /// count towards the user's taste.
    pub followed: Vec<TrackInfo>,
    /// Songs from Spotify's personal playlists, such as On Repeat.
    pub played: Vec<(TrackInfo, Played)>,
    /// Song keys per playlist ID. Sharing a playlist makes songs more similar.
    pub playlists: Vec<(String, Vec<String>)>,
}

/// The period that a personal playlist covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Played {
    In(i32),
    Once,
}
impl Played {
    /// Recognize Spotify's personal playlists by title.
    fn read(title: &str, this_year: i32) -> Option<Self> {
        match title {
            "On Repeat" => Some(Self::In(this_year)),
            "Repeat Rewind" => Some(Self::Once),
            _ => {
                let year = title.strip_prefix("Your Top Songs ")?;
                Some(Self::In(year.parse().ok()?))
            }
        }
    }
}

/// Log a library section that cannot be read and continue without it.
fn unwrap_or_log<T: Default>(part: &str, result: Result<T>) -> T {
    result.unwrap_or_else(|error| {
        log::debug!("GX: {part}: {error:#}");
        T::default()
    })
}

impl Catalog {
    /// Read Spotify's personal playlists, which also cover other devices.
    async fn played(self: &Arc<Self>) -> Vec<(TrackInfo, Played)> {
        super::background::run_prepared(self.played_inner()).await
    }

    async fn played_inner(self: &Arc<Self>) -> Vec<(TrackInfo, Played)> {
        use futures::StreamExt as _;
        let this_year = chrono::Datelike::year(&chrono::Utc::now());
        // One search returns the playlists of the neighboring years too.
        let years = (FIRST_YEAR..=this_year).rev().step_by(2);
        let titles = years.map(|year| format!("Your Top Songs {year}"));
        let titles = titles.chain(["On Repeat".into(), "Repeat Rewind".into()]);
        let playlists = futures::stream::iter(titles)
            .map(|text| async move {
                let search = Search {
                    text,
                    kind: SearchFor::Playlists,
                    limit: 10,
                };
                unwrap_or_log("top songs", self.read(&search).await).playlists
            })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await
            .concat();
        // Titles are not unique, so check that Spotify owns the playlist.
        let personal = playlists.into_iter().filter(|list| list.owner == "spotify");
        let found: HashMap<_, _> = personal
            .filter_map(|list| Some((list.id, Played::read(&list.name, this_year)?)))
            .collect();
        let mut songs = futures::stream::iter(found)
            .map(|(id, played)| async move {
                let tracks = unwrap_or_log("top songs", self.songs(&SongList::Playlist(id)).await);
                tracks
                    .iter()
                    .map(|track| (track.clone(), played))
                    .collect::<Vec<_>>()
            })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await
            .concat();
        songs.retain(|(track, _)| !track.name.is_empty());
        songs
    }

    /// Publish familiar songs before fetching every saved album and playlist.
    /// Keep the remaining requests at background priority.
    pub async fn gx_library(
        self: &Arc<Self>,
        initial: impl FnOnce(&GxLibrary),
    ) -> Result<GxLibrary> {
        let (liked, recent, local) = tokio::join!(
            super::background::run_unbounded(self.liked()),
            self.recent(),
            self.local.all()
        );
        let mut library = GxLibrary {
            saved: recent,
            ..Default::default()
        };
        let problem = match liked {
            Ok(tracks) => {
                library.liked = tracks;
                None
            }
            Err(error) => Some(error),
        };
        let local = unwrap_or_log("local files", local);
        library.saved.extend(local.iter().cloned());
        library.retain_playable();
        initial(&library);
        super::background::run_unbounded(self.complete_library(&mut library)).await;
        library.retain_playable();
        match problem {
            Some(error) if library.liked.is_empty() && library.saved.is_empty() => Err(error),
            _ => Ok(library),
        }
    }

    async fn complete_library(self: &Arc<Self>, library: &mut GxLibrary) {
        let albums = async { self.songs_on(self.saved_albums().await?).await };
        let (albums, playlists, played) = tokio::join!(albums, self.all(Playlists), self.played());
        library.played = played;
        library.add_saved_albums(unwrap_or_log("saved albums", albums));
        let user = self.account.username().await.map(Some);
        let user = unwrap_or_log("user name", user);
        use futures::StreamExt as _;
        let playlists: Vec<_> = futures::stream::iter(unwrap_or_log("playlists", playlists))
            .map(|playlist| {
                let catalog = Arc::clone(self);
                let own = playlist.collaborative || user.as_ref() == Some(&playlist.owner);
                async move {
                    let list = SongList::Playlist(playlist.id.clone());
                    let tracks = unwrap_or_log("playlist", catalog.songs(&list).await);
                    (playlist.id, own, tracks)
                }
            })
            .buffered(4)
            .collect()
            .await;
        for (id, own, tracks) in playlists {
            if tracks.is_empty() {
                continue;
            }
            let keys = tracks
                .iter()
                .filter_map(|track| Some(song_key(&track.name, track.artists.first()?)))
                .collect();
            library.playlists.push((id, keys));
            if own {
                library.saved.extend(tracks.iter().cloned());
            } else {
                library.followed.extend(tracks.iter().cloned());
            }
        }
    }

    /// Make a request for GX when the interface has none waiting.
    pub async fn discover<T, F>(
        &self,
        request: impl FnOnce(Arc<crate::spotify::Client>) -> F,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        self.pace
            .discover(async {
                let client = self.account.client().await?;
                request(client).await
            })
            .await
    }
}

impl GxLibrary {
    fn add_saved_albums(&mut self, mut albums: Vec<TrackInfo>) {
        // URI deduplication keeps the first copy. Recent plays may have no
        // date or a playlist date instead of the album's saved date.
        albums.append(&mut self.saved);
        self.saved = albums;
    }

    fn retain_playable(&mut self) {
        for tracks in [&mut self.liked, &mut self.saved, &mut self.followed] {
            let mut seen = HashSet::new();
            tracks.retain(|track| {
                !track.name.is_empty()
                    && track.is_playable
                    && track.uri.as_ref().is_some_and(|uri| {
                        (uri.starts_with("spotify:track:") || uri.starts_with("mpd:"))
                            && seen.insert(uri.clone())
                    })
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GxLibrary, Played};
    use crate::daemon::catalog::tests::song;

    #[test]
    fn saved_album_dates_take_precedence_over_recent_plays() {
        let mut recent = song(1);
        recent.added_at = chrono::DateTime::from_timestamp(100, 0);
        let mut library = GxLibrary {
            saved: vec![song(0), recent, song(2)],
            ..Default::default()
        };
        library.retain_playable();
        let mut albums = vec![song(0), song(1)];
        let saved = chrono::DateTime::from_timestamp(200, 0);
        for track in &mut albums {
            track.added_at = saved;
        }
        library.add_saved_albums(albums);
        library.retain_playable();
        assert_eq!(library.saved.len(), 3);
        assert_eq!(library.saved[0].added_at, saved);
        assert_eq!(library.saved[1].added_at, saved);
        assert_eq!(library.saved[2].uri, song(2).uri);
    }

    #[test]
    fn personal_playlists_say_when_songs_were_played() {
        let read = |title| Played::read(title, 2026);
        assert_eq!(read("Your Top Songs 2023"), Some(Played::In(2023)));
        assert_eq!(read("On Repeat"), Some(Played::In(2026)));
        assert_eq!(read("Repeat Rewind"), Some(Played::Once));
        for title in ["Your Top Songs", "Your Top Songs 2023 but better", "Top 50"] {
            assert_eq!(read(title), None);
        }
    }
}
