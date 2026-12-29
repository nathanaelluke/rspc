//! The user's Spotify account, or the made-up one of the demo.
use super::{
    CollectionEdit, PlaylistChange,
    client::Client,
    collection,
    demo::{self, Demo},
    login, playlists,
    reads::{self, Resource},
    recent::Recent,
};
use crate::{config::PlaylistExclusions, model::TrackInfo};
use anyhow::{Context, Result};
use librespot_core::{
    authentication::Credentials, config::SessionConfig, session::Session, spclient::RequestStrategy,
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::Mutex,
    time::{sleep, timeout},
};

const RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    NoLogin,
    NotPremium,
    Offline,
}
impl std::fmt::Display for Unavailable {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Offline => "Spotify is temporarily unavailable",
            Self::NoLogin => "Spotify authorization is missing; run rspc login",
            Self::NotPremium => "This Spotify account needs Premium for playback",
        })
    }
}
impl std::error::Error for Unavailable {}

/// Whether the request failed only because of a missing login.
pub fn is_signed_out(error: &anyhow::Error) -> bool {
    error.downcast_ref() == Some(&Unavailable::NoLogin)
}

/// Connect with this login, and keep it if `save` is set. A login that cannot
/// play anything is forgotten.
pub async fn connect(
    credentials: Credentials,
    save: bool,
    audio_cache_mb: u32,
) -> Result<Session, Unavailable> {
    let offline = |error: anyhow::Error| {
        log::warn!("Spotify connection: {error:#}");
        Unavailable::Offline
    };
    let config = SessionConfig {
        proxy: login::proxy(),
        ..Default::default()
    };
    let session = Session::new(config, Some(login::cache(audio_cache_mb).map_err(offline)?));
    session
        .spclient()
        .set_strategy(RequestStrategy::TryTimes(1));
    let subscription = async {
        let connected = session.connect(credentials, save);
        timeout(Duration::from_secs(15), connected).await??;
        let subscription = async {
            loop {
                if let Some(kind) = session.get_user_attribute("type") {
                    return kind;
                }
                sleep(Duration::from_millis(25)).await;
            }
        };
        let subscription = timeout(Duration::from_secs(3), subscription).await;
        subscription.context("Spotify did not report the account subscription")
    };
    let error = match subscription.await {
        Ok(kind) if kind == "premium" => return Ok(session),
        Ok(_) => {
            if let Err(error) = login::forget() {
                log::warn!("could not remove the Spotify login: {error}");
            }
            Unavailable::NotPremium
        }
        Err(error) => offline(error),
    };
    session.shutdown();
    Err(error)
}

#[derive(Default)]
struct Connection {
    client: Option<Arc<Client>>,
    refused: Option<(Unavailable, Instant)>,
}

pub struct Account {
    demo: Option<Demo>,
    recent: Recent,
    connection: Mutex<Connection>,
    audio_cache_mb: AtomicU32,
}

impl Account {
    /// Recently played songs are only saved if there is a file for them.
    pub fn spotify(recent: Option<PathBuf>) -> Self {
        Self {
            demo: None,
            recent: Recent::new(recent),
            connection: Default::default(),
            audio_cache_mb: AtomicU32::new(256),
        }
    }
    pub fn demo() -> Self {
        Self {
            demo: Some(Demo::default()),
            ..Self::spotify(None)
        }
    }
    pub fn is_demo(&self) -> bool {
        self.demo.is_some()
    }

    pub async fn client(&self) -> Result<Arc<Client>, Unavailable> {
        // Tests must never use the login of whoever runs them.
        if cfg!(test) || self.is_demo() {
            return Err(Unavailable::NoLogin);
        }
        let mut connection = self.connection.lock().await;
        if let Some(client) = &connection.client
            && !client.session.is_invalid()
        {
            return Ok(Arc::clone(client));
        }
        if let Some((reason, at)) = connection.refused
            && (reason == Unavailable::NotPremium || at.elapsed() < RETRY_AFTER)
        {
            return Err(reason);
        }
        *connection = Connection::default();
        let credentials = login::credentials().ok_or(Unavailable::NoLogin)?;
        let cache = self.audio_cache_mb.load(Ordering::Relaxed);
        // This does not save the login again, because the user may have signed out
        // in the meantime.
        match connect(credentials, false, cache).await {
            Ok(session) => {
                let client = Arc::new(Client::new(session));
                connection.client = Some(Arc::clone(&client));
                Ok(client)
            }
            Err(reason) => {
                connection.refused = Some((reason, Instant::now()));
                Err(reason)
            }
        }
    }
    /// Forget the connection after the login changed.
    pub async fn disconnect(&self) {
        let connection = std::mem::take(&mut *self.connection.lock().await);
        if let Some(client) = connection.client {
            client.session.shutdown();
        }
    }
    pub fn auth_description(&self) -> &'static str {
        match self.connection.try_lock() {
            Err(_) => "connecting",
            Ok(connection) => match &connection.client {
                Some(client) if !client.session.is_invalid() => "signed_in",
                _ => "not_connected",
            },
        }
    }
    pub fn set_audio_cache_mb(&self, mb: u32) {
        self.audio_cache_mb.store(mb, Ordering::Relaxed);
    }

    /// The JSON of the reply.
    pub async fn read(
        &self,
        resource: &Resource,
        offset: usize,
        rules: &PlaylistExclusions,
    ) -> Result<String> {
        match &self.demo {
            Some(demo) => reads::from_demo(demo, resource, offset, rules),
            None => reads::from_spotify(&*self.client().await?, resource, offset, rules).await,
        }
    }
    /// The demo can only save songs that it was told about. Spotify knows all songs.
    pub fn introduce(&self, tracks: &[TrackInfo]) {
        if let Some(demo) = &self.demo {
            demo.introduce(tracks);
        }
    }
    pub fn recent(&self) -> Vec<TrackInfo> {
        if self.is_demo() {
            demo::tracks()
        } else {
            self.recent.load()
        }
    }
    /// Add a song to the recently played ones. This writes a file.
    pub fn record(&self, track: &TrackInfo) {
        self.recent.record(track);
    }

    pub async fn edit_playlist(&self, id: &str, change: PlaylistChange) -> Result<()> {
        match &self.demo {
            Some(demo) => demo.edit_playlist(id, change),
            None => playlists::edit(&*self.client().await?, id, change).await,
        }
    }
    pub async fn create_playlist(&self, name: &str, uris: Vec<String>) -> Result<()> {
        match &self.demo {
            Some(demo) => demo.create_playlist(name, &uris),
            None => playlists::create(&*self.client().await?, name, uris).await,
        }
    }
    pub async fn remove_playlist(&self, id: &str) -> Result<()> {
        match &self.demo {
            Some(demo) => {
                demo.remove_playlist(id);
                Ok(())
            }
            None => playlists::remove(&*self.client().await?, id).await,
        }
    }
    /// Change songs in Liked Songs, saved albums or followed artists. Returns how
    /// many entries were added and removed.
    pub async fn edit_saved(
        &self,
        uris: &[String],
        edit: CollectionEdit,
    ) -> Result<(usize, usize)> {
        match &self.demo {
            Some(demo) => demo.edit_saved(uris, edit),
            None => collection::edit(&*self.client().await?, uris, edit).await,
        }
    }
}
