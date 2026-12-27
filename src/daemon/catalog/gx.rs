//! The library as GX sees it, and access to its Spotify requests.
use super::*;
use crate::daemon::gx::song_key;
use std::{collections::HashSet, future::Future};

/// The first year with top songs.
const FIRST_YEAR: i32 = 2016;

/// Songs by how certain it is that the user knows them.
#[derive(Default)]
pub struct GxLibrary {
    pub liked: Vec<TrackInfo>,
    /// Saved albums, own playlists, recent plays and local files.
    pub saved: Vec<TrackInfo>,
    /// Playlists by others. Their songs may be known, so they are not new,
    /// but they say nothing about taste.
    pub followed: Vec<TrackInfo>,
    /// What the user played most, on any device.
    pub played: Vec<(TrackInfo, Played)>,
    /// The keys of the songs in each playlist, by its ID. Songs that share a
    /// playlist go together.
    pub playlists: Vec<(String, Vec<String>)>,
}

/// When songs were played a lot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Played {
    In(i32),
    Once,
}
impl Played {
    /// Spotify makes these playlists for everyone, by their title.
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

/// GX makes do without a part of the library that cannot be read.
fn or_nothing<T: Default>(part: &str, result: Result<T>) -> T {
    result.unwrap_or_else(|error| {
        log::debug!("GX: {part}: {error:#}");
        T::default()
    })
}

impl Catalog {
    /// What Spotify knows about what the user plays, on this computer or not.
    async fn played(self: &Arc<Self>) -> Vec<(TrackInfo, Played)> {
        let this_year = chrono::Datelike::year(&chrono::Utc::now());
        // One search answers with the years around it as well.
        let years = (FIRST_YEAR..=this_year).rev().step_by(2);
        let titles = years.map(|year| format!("Your Top Songs {year}"));
        let titles = titles.chain(["On Repeat".into(), "Repeat Rewind".into()]);
        let searches = titles.map(|title| async move {
            let query = [
                ("q", title),
                ("type", "playlist".into()),
                ("limit", "10".into()),
            ];
            let page = self.get("personal-search", &query).await;
            or_nothing("top songs", page)
        });
        let mut found: HashMap<String, Played> = HashMap::new();
        for page in futures::future::join_all(searches).await {
            for playlist in page["playlists"]["items"].as_array().into_iter().flatten() {
                // Anyone can give a playlist this title.
                if playlist["owner"]["id"] == "spotify"
                    && let Some(id) = playlist["id"].as_str()
                    && let Some(played) =
                        Played::read(playlist["name"].as_str().unwrap_or(""), this_year)
                {
                    found.insert(id.to_owned(), played);
                }
            }
        }
        let lists = found.into_iter().map(|(id, played)| async move {
            let tracks = self.playlist_view(&format!("playlists/{id}/tracks")).await;
            let tracks = or_nothing("top songs", tracks);
            let songs = tracks.iter().map(|track| (track.clone(), played));
            songs.collect::<Vec<_>>()
        });
        let mut songs = futures::future::join_all(lists).await.concat();
        songs.retain(|(track, _)| {
            let uri = track.uri.as_ref();
            !track.name.is_empty() && uri.is_some_and(|uri| uri.starts_with("spotify:track:"))
        });
        songs
    }

    /// Everything in the library that can be read now. Missing parts are
    /// logged; only having nothing at all is an error.
    pub async fn gx_library(self: &Arc<Self>) -> Result<GxLibrary> {
        let mut library = GxLibrary::default();
        let albums = async { self.album_tracks_many(&self.saved_albums().await?).await };
        let (liked, albums, recent, local, playlists, played) = tokio::join!(
            self.liked(),
            albums,
            self.recent(),
            self.local.all(),
            self.pages("me/playlists"),
            self.played()
        );
        library.played = played;
        let mut problem = None;
        match liked {
            Ok(tracks) => library.liked = tracks,
            Err(error) => problem = Some(error),
        }
        library.saved.extend(or_nothing("saved albums", albums));
        library.saved.extend(or_nothing("recent songs", recent));
        let local = or_nothing("local files", local);
        library.saved.extend(local.iter().cloned());
        let user = crate::spotify::discover::username().await.map(Some);
        let user = or_nothing("user name", user);
        for playlist in or_nothing("playlists", playlists) {
            let Some(id) = playlist["id"].as_str() else {
                continue;
            };
            let own = playlist["collaborative"] == true
                || user.is_some() && playlist["owner"]["id"].as_str() == user.as_deref();
            let tracks = self.playlist_view(&format!("playlists/{id}/tracks")).await;
            let tracks = or_nothing("playlist", tracks);
            if tracks.is_empty() {
                continue;
            }
            let keys = tracks
                .iter()
                .filter_map(|track| Some(song_key(&track.name, track.artists.first()?)))
                .collect();
            library.playlists.push((id.to_owned(), keys));
            if own {
                library.saved.extend(tracks.iter().cloned());
            } else {
                library.followed.extend(tracks.iter().cloned());
            }
        }
        for tracks in [
            &mut library.liked,
            &mut library.saved,
            &mut library.followed,
        ] {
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
        match problem {
            Some(error) if library.liked.is_empty() && library.saved.is_empty() => Err(error),
            _ => Ok(library),
        }
    }

    /// Run a request for GX between those of the interface.
    pub async fn discover<T>(&self, request: impl Future<Output = Result<T>>) -> Result<T> {
        let resting = || async {
            self.cooldown
                .lock()
                .await
                .is_some_and(|until| until > std::time::Instant::now())
        };
        ensure!(!self.demo, "demo backend has no Spotify connection");
        ensure!(!resting().await, "Spotify is cooling down");
        let _permit = self.discovery.acquire().await?;
        // The interface goes first.
        while self.foreground.load(Ordering::Relaxed) > 0 || self.limit.available_permits() < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        ensure!(!resting().await, "Spotify is cooling down");
        let result = tokio::time::timeout(Duration::from_secs(20), request)
            .await
            .context("Spotify did not answer in time")?;
        if let Err(error) = &result
            && error
                .downcast_ref::<crate::spotify::ApiError>()
                .is_some_and(|error| {
                    !error.endpoint_quota && error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
                })
        {
            *self.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(30));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::Played;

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
