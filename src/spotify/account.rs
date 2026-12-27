//! The account behind the catalog: a real one on Spotify, or the demo.
use super::{
    CollectionEdit, PlaylistChange,
    catalog::{collection, playlists},
    connection,
    demo::Demo,
    reads::Read,
    recent::Recent,
};
use crate::{config::PlaylistExclusions, model::TrackInfo};
use anyhow::Result;
use std::path::PathBuf;

pub enum Account {
    Spotify { recent: Recent },
    Demo(Demo),
}

impl Account {
    /// Recently played songs are only saved if there is a file for them.
    pub fn spotify(recent: Option<PathBuf>) -> Self {
        Self::Spotify {
            recent: Recent::new(recent),
        }
    }
    pub fn demo() -> Self {
        Self::Demo(Demo::default())
    }
    pub fn is_demo(&self) -> bool {
        matches!(self, Self::Demo(_))
    }

    pub async fn read<R: Read>(&self, read: &R, rules: &PlaylistExclusions) -> Result<R::Reply> {
        match self {
            Self::Spotify { .. } => read.send(&*connection::current().await?, rules).await,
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
            Self::Spotify { recent } => recent.load(),
            Self::Demo(_) => super::demo::tracks(),
        }
    }
    /// Add a song to the recently played ones. This writes a file.
    pub fn record(&self, track: &TrackInfo) {
        if let Self::Spotify { recent } = self {
            recent.record(track);
        }
    }

    pub async fn edit_playlist(&self, id: &str, change: PlaylistChange) -> Result<()> {
        match self {
            Self::Spotify { .. } => {
                playlists::edit(&*connection::current().await?, id, change).await
            }
            Self::Demo(demo) => demo.edit_playlist(id, change),
        }
    }
    pub async fn create_playlist(&self, name: &str, uris: Vec<String>) -> Result<()> {
        match self {
            Self::Spotify { .. } => {
                playlists::create_with(&*connection::current().await?, name, uris).await
            }
            Self::Demo(demo) => demo.create_playlist(name, &uris),
        }
    }
    pub async fn remove_playlist(&self, id: &str) -> Result<()> {
        match self {
            Self::Spotify { .. } => {
                let uri = format!("spotify:playlist:{id}");
                playlists::unlist(&*connection::current().await?, &uri).await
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
            Self::Spotify { .. } => {
                collection::edit_tracks(&*connection::current().await?, uris, edit).await
            }
            Self::Demo(demo) => demo.edit_liked(uris, edit),
        }
    }
    /// Save or remove an album or artist. Returns how many entries changed.
    pub async fn update_saved(&self, uri: &str, edit: CollectionEdit) -> Result<usize> {
        match self {
            Self::Spotify { .. } => {
                collection::update_saved(&*connection::current().await?, uri, edit).await
            }
            Self::Demo(demo) => demo.update_saved(uri, edit),
        }
    }
}
