//! The library as GX sees it, and access to its Spotify requests.
use super::*;
use crate::daemon::gx::song_key;
use std::{collections::HashSet, future::Future};

/// Songs by how certain it is that the user knows them.
#[derive(Default)]
pub struct GxLibrary {
    pub liked: Vec<TrackInfo>,
    /// Saved albums, own playlists, recent plays and local files.
    pub saved: Vec<TrackInfo>,
    /// Playlists by others. Their songs may be known, so they are not new,
    /// but they say nothing about taste.
    pub followed: Vec<TrackInfo>,
    /// The keys of the songs in each playlist, by its ID. Songs that share a
    /// playlist go together.
    pub playlists: Vec<(String, Vec<String>)>,
}

impl Catalog {
    /// Everything in the library that can be read now. Missing parts are
    /// logged; only having nothing at all is an error.
    pub async fn gx_library(self: &Arc<Self>) -> Result<GxLibrary> {
        let mut library = GxLibrary::default();
        let albums = async { self.album_tracks_many(&self.saved_albums().await?).await };
        let (liked, albums, recent, local, playlists) = tokio::join!(
            self.liked(),
            albums,
            self.recent(),
            self.local.all(),
            self.pages("me/playlists")
        );
        let mut problem = None;
        match liked {
            Ok(tracks) => library.liked = tracks,
            Err(error) => problem = Some(error),
        }
        match albums {
            Ok(tracks) => library.saved.extend(tracks),
            Err(error) => log::debug!("GX: saved albums: {error:#}"),
        }
        library.saved.extend(recent.unwrap_or_default());
        if let Ok(local) = local {
            library.saved.extend(local.iter().cloned());
        }
        let user = crate::spotify::discover::username().await.ok();
        for playlist in playlists.unwrap_or_default() {
            let Some(id) = playlist["id"].as_str() else {
                continue;
            };
            let own = playlist["collaborative"] == true
                || user.is_some() && playlist["owner"]["id"].as_str() == user.as_deref();
            let tracks = match self.playlist_view(&format!("playlists/{id}/tracks")).await {
                Ok(tracks) => tracks,
                Err(error) => {
                    log::debug!("GX: playlist: {error:#}");
                    continue;
                }
            };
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
        // Leave most slots to the interface.
        while self.foreground.load(Ordering::Relaxed) > 0 || self.limit.available_permits() < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _permit = self.limit.acquire().await?;
        ensure!(!resting().await, "Spotify is cooling down");
        let result = tokio::time::timeout(Duration::from_secs(20), request)
            .await
            .context("Spotify did not answer in time")?;
        if let Err(error) = &result
            && error
                .downcast_ref::<crate::spotify::ApiError>()
                .is_some_and(|error| error.status == reqwest::StatusCode::TOO_MANY_REQUESTS)
        {
            *self.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(30));
        }
        result
    }
}
