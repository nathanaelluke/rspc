//! Only Spotify session, pairing and catalog protocol code; no application runtime.
mod auth;
mod catalog;
use catalog::{collection as library, playlists, search};
pub(crate) use library::CollectionEdit;
mod protocol {
    include!(concat!(env!("OUT_DIR"), "/spotify-protocol/mod.rs"));
}
pub(crate) mod client;
pub(crate) mod connect_auth;
pub mod connection;
pub mod login;
mod people;
mod request;
use anyhow::{Result, bail};
pub(crate) use request::ApiError;
use serde_json::Value;
use std::sync::OnceLock;

const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
/// Spotify's desktop app, which librespot signs in as to read the catalog.
const DESKTOP_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
/// Spotify's Soloist, whose saved login rspc renews when nothing else is signed in.
const SOLOIST_CLIENT_ID: &str = "334d00fed24f4e7b9abbe02ee28e0b5f";

#[derive(Clone, Debug)]
pub enum PlaylistChange {
    Add {
        uris: Vec<String>,
        position: Option<usize>,
    },
    Replace {
        uris: Vec<String>,
    },
    Remove {
        entries: Vec<(usize, String)>,
    },
    Move {
        entries: Vec<(usize, String)>,
        to: usize,
    },
    Clear,
    Rename(String),
}
pub async fn edit_playlist(id: &str, change: PlaylistChange) -> Result<()> {
    let session = connection::current().await?;
    playlists::edit(&session, id, change).await
}
/// Returns how many songs were added and removed.
pub async fn edit_liked_tracks(uris: &[String], edit: CollectionEdit) -> Result<(usize, usize)> {
    let session = connection::current().await?;
    library::edit_tracks(&session, uris, edit).await
}
pub async fn update_saved_item(uri: &str, remove: bool) -> Result<usize> {
    let session = connection::current().await?;
    library::update_saved(&session, uri, remove).await
}
/// The account's crossfade in seconds.
pub async fn crossfade() -> Result<u8> {
    Ok(connection::current().await?.crossfade().await?)
}
pub async fn set_crossfade(seconds: u8) -> Result<()> {
    Ok(connection::current().await?.set_crossfade(seconds).await?)
}
pub async fn create_playlist(name: &str, uris: Vec<String>) -> Result<()> {
    let session = connection::current().await?;
    let id = playlists::create(&session, name).await?;
    if !uris.is_empty()
        && let Err(error) = playlists::edit(
            &session,
            &id,
            PlaylistChange::Add {
                uris,
                position: None,
            },
        )
        .await
    {
        if let Err(cleanup) = playlists::unlist(&session, &format!("spotify:playlist:{id}")).await {
            log::warn!("could not remove the unfinished playlist: {cleanup:#}");
        }
        return Err(error);
    }
    Ok(())
}
pub async fn remove_playlist(id: &str) -> Result<()> {
    let session = connection::current().await?;
    playlists::unlist(&session, &format!("spotify:playlist:{id}")).await
}
pub fn http() -> &'static reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(12))
            .build()
            .unwrap()
    })
}
pub async fn get(
    path: &str,
    q: &[(&str, String)],
    exclusions: &crate::config::PlaylistExclusions,
) -> Result<Value> {
    let s = connection::current().await?;
    let paging = request::Window::query(q, 100);
    let parts: Vec<_> = path.trim_matches('/').split('/').collect();
    match parts.as_slice() {
        ["me", "playlists"] => playlists::user_playlists(&s, q, exclusions).await,
        ["me", "tracks"] => library::saved_tracks(&s, paging).await,
        ["me", "albums"] => library::saved_albums(&s, paging).await,
        ["me", "following"] => library::followed_artists(&s, q).await,
        ["me", "following", "users"] => people::following(&s).await,
        ["users", id, "profile"] => people::profile(&s, id).await,
        ["me", "player", "recently-played"] => {
            Ok(serde_json::json!({"items":load_recent(),"next":null}))
        }
        ["tracks"] => {
            catalog::tracks_by_ids(&s, request::parameter(q, "ids").unwrap_or_default()).await
        }
        ["tracks", id] => catalog::track(&s, id).await,
        ["albums", id] => catalog::album(&s, id).await,
        ["albums", id, "tracks"] => catalog::album_tracks(&s, id, paging).await,
        ["artists", id, "albums"] => catalog::artist_albums(&s, id, paging).await,
        ["playlists", id, "tracks"] => playlists::playlist_items(&s, id, q).await,
        ["search" | "personal-search"] => search::search(&s, q).await,
        _ => bail!("unsupported Spotify read: {path}"),
    }
}
/// Requests for GX. Each is one round trip, except for `banned`.
pub mod discover {
    use super::{catalog::discovery, connection};
    use anyhow::Result;
    pub use discovery::{BATCH, Circle, Facts, Neighbors};
    use std::collections::HashMap;

    pub async fn facts(uris: &[String]) -> Result<HashMap<String, Facts>> {
        let session = connection::current().await?;
        discovery::facts(&session, uris).await
    }
    pub async fn neighbors(artists: &[String]) -> Result<HashMap<String, Neighbors>> {
        let session = connection::current().await?;
        discovery::neighbors(&session, artists).await
    }
    pub async fn circles(artists: &[String]) -> Result<HashMap<String, Circle>> {
        let session = connection::current().await?;
        discovery::circles(&session, artists).await
    }
    pub async fn album_songs(albums: &[String]) -> Result<HashMap<String, Vec<String>>> {
        let session = connection::current().await?;
        discovery::album_songs(&session, albums).await
    }
    pub async fn username() -> Result<String> {
        let session = connection::current().await?;
        Ok(session.username())
    }
    pub async fn more_like(songs: &[String]) -> Result<Vec<String>> {
        let session = connection::current().await?;
        discovery::more_like(&session, songs).await
    }
    pub async fn banned() -> Result<Vec<String>> {
        let session = connection::current().await?;
        discovery::banned(&session).await
    }
}
fn recent_file() -> std::path::PathBuf {
    crate::paths::state().join("recent.json")
}
pub fn load_recent() -> Vec<Value> {
    if cfg!(test) {
        return Vec::new();
    }
    std::fs::read(recent_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
pub fn record(track: &crate::model::TrackInfo) {
    // Unit tests share the developer's home. Player integration tests use isolated XDG paths.
    if cfg!(test) {
        return;
    }
    // Parallel updates may arrive while songs change quickly.
    static WRITES: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _write = WRITES.lock();
    let mut recent = load_recent();
    let value = serde_json::json!({"track":track,"played_at":chrono::Utc::now().to_rfc3339()});
    recent.retain(|v| v["track"]["uri"].as_str() != track.uri.as_deref());
    recent.insert(0, value);
    recent.truncate(50);
    let saved = serde_json::to_vec(&recent)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| crate::paths::write_private_file_atomic(&recent_file(), &bytes));
    if let Err(error) = saved {
        log::warn!("saving recently played songs: {error:#}");
    }
}
