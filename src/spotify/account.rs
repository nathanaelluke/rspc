//! Catalog backend dispatch (live Spotify vs demo).
use super::{
    CollectionEdit, PlaylistChange,
    catalog::{collection, playlists},
    client::Client,
    connection::{SpotifySession, Unavailable},
    demo::Demo,
    reads::Read,
    recent::Recent,
};
use crate::{config::PlaylistExclusions, model::TrackInfo};
use anyhow::Result;
use librespot_core::session::Session;
use std::{path::PathBuf, sync::Arc};

pub enum Account {
    Spotify {
        session: Arc<SpotifySession>,
        recent: Recent,
    },
    Demo(Demo),
}

impl Account {
    /// Recently played songs are only saved if there is a file for them.
    pub fn spotify(recent: Option<PathBuf>) -> Self {
        Self::Spotify {
            session: Arc::new(SpotifySession::new()),
            recent: Recent::new(recent),
        }
    }
    #[cfg(test)]
    pub fn spotify_offline(recent: Option<PathBuf>) -> Self {
        Self::Spotify {
            session: Arc::new(SpotifySession::offline()),
            recent: Recent::new(recent),
        }
    }
    pub fn demo() -> Self {
        Self::Demo(Demo::default())
    }
    pub fn is_demo(&self) -> bool {
        matches!(self, Self::Demo(_))
    }

    pub(crate) async fn client(&self) -> Result<Arc<Client>, Unavailable> {
        match self {
            Self::Spotify { session, .. } => session.current().await,
            Self::Demo(_) => Err(Unavailable::NoLogin),
        }
    }

    pub(crate) async fn playback_session(&self) -> Result<Session> {
        match self {
            Self::Spotify { session, .. } => session.playback_session().await,
            Self::Demo(_) => Err(Unavailable::NoLogin.into()),
        }
    }

    pub(crate) async fn reset_session(&self) {
        if let Self::Spotify { session, .. } = self {
            session.reset().await;
        }
    }

    pub(crate) fn auth_description(&self) -> &'static str {
        match self {
            Self::Spotify { session, .. } => session.description(),
            Self::Demo(_) => "not_connected",
        }
    }

    pub(crate) fn set_audio_cache_mb(&self, mb: u32) {
        if let Self::Spotify { session, .. } = self {
            session.set_audio_cache_mb(mb);
        }
    }

    pub(crate) async fn username(&self) -> Result<String> {
        Ok(self.client().await?.username())
    }

    pub async fn read<R: Read>(&self, read: &R, rules: &PlaylistExclusions) -> Result<R::Reply> {
        match self {
            Self::Spotify { session, .. } => read.send(&*session.current().await?, rules).await,
            Self::Demo(demo) => read.demo(demo, rules),
        }
    }
    /// The demo can only save songs that it was told about. Spotify knows all songs.
    pub fn introduce(&self, tracks: &[TrackInfo]) {
        if let Self::Demo(demo) = self {
            demo.introduce(tracks);
        }
    }
    pub fn recent(&self) -> Vec<TrackInfo> {
        match self {
            Self::Spotify { recent, .. } => recent.load(),
            Self::Demo(_) => super::demo::tracks(),
        }
    }
    /// Add a song to the recently played ones. This writes a file.
    pub fn record(&self, track: &TrackInfo) {
        if let Self::Spotify { recent, .. } = self {
            recent.record(track);
        }
    }

    pub async fn edit_playlist(&self, id: &str, change: PlaylistChange) -> Result<()> {
        match self {
            Self::Spotify { session, .. } => {
                playlists::edit(&*session.current().await?, id, change).await
            }
            Self::Demo(demo) => demo.edit_playlist(id, change),
        }
    }
    pub async fn create_playlist(&self, name: &str, uris: Vec<String>) -> Result<()> {
        match self {
            Self::Spotify { session, .. } => {
                playlists::create_with(&*session.current().await?, name, uris).await
            }
            Self::Demo(demo) => demo.create_playlist(name, &uris),
        }
    }
    pub async fn remove_playlist(&self, id: &str) -> Result<()> {
        match self {
            Self::Spotify { session, .. } => {
                let uri = format!("spotify:playlist:{id}");
                playlists::unlist(&*session.current().await?, &uri).await
            }
            Self::Demo(demo) => {
                demo.remove_playlist(id);
                Ok(())
            }
        }
    }
    /// Returns how many songs were added and removed.
    pub async fn edit_liked(
        &self,
        uris: &[String],
        edit: CollectionEdit,
    ) -> Result<(usize, usize)> {
        match self {
            Self::Spotify { session, .. } => {
                collection::edit_tracks(&*session.current().await?, uris, edit).await
            }
            Self::Demo(demo) => demo.edit_liked(uris, edit),
        }
    }
    /// Save or remove an album or artist. Returns how many entries changed.
    pub async fn update_saved(&self, uri: &str, edit: CollectionEdit) -> Result<usize> {
        match self {
            Self::Spotify { session, .. } => {
                collection::update_saved(&*session.current().await?, uri, edit).await
            }
            Self::Demo(demo) => demo.update_saved(uri, edit),
        }
    }
}
