//! Owned Spotify session manager for catalog queries and in-process playback.
use super::{client::Client, login};
use anyhow::{Context, Result};
use librespot_core::{authentication::Credentials, config::SessionConfig, session::Session};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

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

#[derive(Default)]
struct Manager {
    client: Option<Arc<Client>>,
    refusal: Option<(Unavailable, Instant)>,
}
impl Manager {
    fn ready(&self) -> Option<Arc<Client>> {
        self.client
            .as_ref()
            .filter(|client| !client.is_invalid())
            .cloned()
    }
    fn blocked(&self, now: Instant) -> Option<Unavailable> {
        self.refusal
            .filter(|(reason, at)| {
                *reason == Unavailable::NotPremium
                    || now.duration_since(*at) < Duration::from_secs(30)
            })
            .map(|(reason, _)| reason)
    }
    fn publish(
        &mut self,
        result: Result<Option<Client>, OpenError>,
    ) -> Result<Arc<Client>, Unavailable> {
        self.client = None;
        self.refusal = None;
        match result {
            Ok(Some(client)) => {
                let client = Arc::new(client);
                self.client = Some(Arc::clone(&client));
                Ok(client)
            }
            Ok(None) => Err(Unavailable::NoLogin),
            Err(error) => {
                let (reason, detail) = match error {
                    OpenError::NotPremium => (
                        Unavailable::NotPremium,
                        anyhow::anyhow!("Spotify Premium is required"),
                    ),
                    OpenError::Other(error) => (Unavailable::Offline, error),
                };
                if reason == Unavailable::NotPremium
                    && let Err(error) = login::forget()
                {
                    log::warn!("could not remove the Spotify login: {error}");
                }
                self.refusal = Some((reason, Instant::now()));
                log::warn!("Spotify connection: {detail:#}");
                Err(reason)
            }
        }
    }
}

enum OpenError {
    NotPremium,
    Other(anyhow::Error),
}
impl From<anyhow::Error> for OpenError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// Owned, isolated Spotify session lifecycle controller (no process-global state).
pub struct SpotifySession {
    enabled: bool,
    manager: Mutex<Manager>,
    audio_cache_mb: AtomicU32,
}

impl Default for SpotifySession {
    fn default() -> Self {
        Self::new()
    }
}

impl SpotifySession {
    pub fn new() -> Self {
        Self {
            enabled: true,
            manager: Mutex::new(Manager::default()),
            audio_cache_mb: AtomicU32::new(256),
        }
    }

    #[cfg(test)]
    pub fn offline() -> Self {
        Self {
            enabled: false,
            manager: Mutex::new(Manager::default()),
            audio_cache_mb: AtomicU32::new(256),
        }
    }

    pub fn set_audio_cache_mb(&self, mb: u32) {
        self.audio_cache_mb.store(mb, Ordering::Relaxed);
    }

    pub async fn current(&self) -> Result<Arc<Client>, Unavailable> {
        if !self.enabled {
            return Err(Unavailable::NoLogin);
        }
        let mut state = self.manager.lock().await;
        if let Some(client) = state.ready() {
            return Ok(client);
        }
        if let Some(reason) = state.blocked(Instant::now()) {
            return Err(reason);
        }
        let cache_mb = self.audio_cache_mb.load(Ordering::Relaxed);
        state.publish(
            open_cached(login::cache_with_audio_limit(Some(cache_mb)), |c, p| {
                open_catalog(c, p, Some(cache_mb))
            })
            .await,
        )
    }

    /// Authenticated `librespot` session shared with the in-process audio player.
    pub(crate) async fn playback_session(&self) -> Result<Session> {
        let client = self.current().await.map_err(anyhow::Error::from)?;
        client
            .catalog_session()
            .context("Spotify session unavailable")
    }

    /// Drop the cached Spotify session and backoff state (called on live login/logout).
    pub async fn reset(&self) {
        let mut state = self.manager.lock().await;
        if let Some(client) = state.client.take() {
            client.shutdown();
        }
        state.refusal = None;
    }

    pub(crate) fn description(&self) -> &'static str {
        match self.manager.try_lock() {
            Err(_) => "connecting",
            Ok(state) => match state.ready() {
                None => "not_connected",
                Some(_) => "signed_in",
            },
        }
    }
}

/// Verify credentials against Spotify Premium and persist them to disk,
/// shutting down the temporary CLI session immediately afterward.
pub async fn log_in(credentials: Credentials) -> Result<(), Unavailable> {
    let mut manager = Manager::default();
    let ok = manager
        .publish(open_catalog(credentials, true, None).await.map(Some))
        .map(|_| ());
    if let Some(client) = manager.client.take() {
        client.shutdown();
    }
    ok
}

async fn open_cached(
    cache: Result<librespot_core::cache::Cache>,
    connect: impl AsyncFnOnce(Credentials, bool) -> Result<Client, OpenError>,
) -> Result<Option<Client>, OpenError> {
    let Some(credentials) = cache?.credentials() else {
        return Ok(None);
    };
    // Logout may remove the file while the daemon is authenticating.
    connect(credentials, false).await.map(Some)
}

async fn open_catalog(
    credentials: Credentials,
    persist: bool,
    audio_cache_mb: Option<u32>,
) -> Result<Client, OpenError> {
    Ok(Client::new(
        open_session(credentials, persist, audio_cache_mb).await?,
    ))
}

async fn open_session(
    credentials: Credentials,
    persist: bool,
    audio_cache_mb: Option<u32>,
) -> Result<Session, OpenError> {
    let native = Session::new(
        SessionConfig {
            proxy: login::proxy(),
            ..Default::default()
        },
        Some(login::cache_with_audio_limit(audio_cache_mb)?),
    );
    native
        .spclient()
        .set_strategy(librespot_core::spclient::RequestStrategy::TryTimes(1));
    let ready = async {
        native.connect(credentials, persist).await?;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(kind) = native.get_user_attribute("type") {
                    return kind;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("Spotify did not report the account subscription")
    };
    let result = tokio::time::timeout(Duration::from_secs(18), ready)
        .await
        .context("Spotify does not answer")
        .and_then(|result| result);
    match result {
        Ok(kind) if kind == "premium" => Ok(native),
        Ok(_) => {
            native.shutdown();
            Err(OpenError::NotPremium)
        }
        Err(error) => {
            native.shutdown();
            Err(OpenError::Other(error))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cached_reconnect_cannot_restore_credentials_deleted_during_login() {
        let dir = tempfile::tempdir().unwrap();
        let cache = librespot_core::cache::Cache::new(Some(dir.path()), None, None, None).unwrap();
        cache.save_credentials(&Credentials::with_access_token("test"));
        let path = dir.path().join("credentials.json");
        let result = open_cached(Ok(cache.clone()), async |credentials, persist| {
            std::fs::remove_file(&path).unwrap();
            if persist {
                cache.save_credentials(&credentials);
            }
            Err(OpenError::Other(anyhow::anyhow!("offline")))
        })
        .await;
        assert!(matches!(result, Err(OpenError::Other(_))));
        assert!(!path.exists());
    }

    #[test]
    fn reconnects_back_off_unless_refused() {
        let mut state = Manager::default();
        let now = Instant::now();
        state.refusal = Some((Unavailable::Offline, now));
        assert_eq!(
            state.blocked(now + Duration::from_secs(1)),
            Some(Unavailable::Offline)
        );
        assert_eq!(state.blocked(now + Duration::from_secs(31)), None);
        state.refusal = Some((Unavailable::NotPremium, now));
        assert_eq!(
            state.blocked(now + Duration::from_secs(60)),
            Some(Unavailable::NotPremium)
        );
    }

    #[test]
    fn no_credentials_does_not_poison_a_future_login() {
        let mut state = Manager::default();
        assert_eq!(state.publish(Ok(None)).err(), Some(Unavailable::NoLogin));
        assert!(state.blocked(Instant::now()).is_none());
    }
}
