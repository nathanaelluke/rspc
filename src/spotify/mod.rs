//! Only Spotify session, pairing and catalog protocol code; no application runtime.
mod account;
mod auth;
mod catalog;
pub mod demo;
mod protocol {
    include!(concat!(env!("OUT_DIR"), "/spotify-protocol/mod.rs"));
}
pub(crate) mod client;
pub(crate) mod connect_auth;
pub mod connection;
pub mod login;
mod people;
pub mod reads;
mod recent;
pub mod records;
mod request;

pub use account::Account;
use anyhow::Result;
pub(crate) use catalog::collection::CollectionEdit;
pub(crate) use request::ApiError;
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
/// The account's crossfade in seconds.
pub async fn crossfade() -> Result<u8> {
    Ok(connection::current().await?.crossfade().await?)
}
pub async fn set_crossfade(seconds: u8) -> Result<()> {
    Ok(connection::current().await?.set_crossfade(seconds).await?)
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
