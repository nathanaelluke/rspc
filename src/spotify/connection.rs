//! Spotify session manager for both catalog queries and in-process playback.
use super::{client::Client, login};
use anyhow::{Context, Result};
use librespot_core::{authentication::Credentials, config::SessionConfig, session::Session};
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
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

fn manager() -> &'static Mutex<Manager> {
    static VALUE: OnceLock<Mutex<Manager>> = OnceLock::new();
    VALUE.get_or_init(|| Mutex::new(Manager::default()))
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

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Allow this process to use the saved Spotify login (daemon only).
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub async fn current() -> Result<Arc<Client>, Unavailable> {
    if !ENABLED.load(Ordering::Relaxed) {
        return Err(Unavailable::NoLogin);
    }
    let mut state = manager().lock().await;
    if let Some(client) = state.ready() {
        return Ok(client);
    }
    if let Some(reason) = state.blocked(Instant::now()) {
        return Err(reason);
    }
    state.publish(open_cached(login::cache(), open_catalog).await)
}

/// Authenticated `librespot` session shared with the in-process audio player.
pub(crate) async fn playback_session() -> Result<Session> {
    let client = current().await.map_err(anyhow::Error::from)?;
    client
        .catalog_session()
        .context("Spotify session unavailable")
}

pub async fn log_in(credentials: Credentials) -> Result<(), Unavailable> {
    let mut state = manager().lock().await;
    let ok = state
        .publish(open_catalog(credentials, true).await.map(Some))
        .map(|_| ());
    // Shut down and drop the temporary CLI session so it does not linger.
    if let Some(client) = state.client.take() {
        client.shutdown();
    }
    ok
}

/// Drop the cached Spotify session and backoff state (called on live login/logout).
pub async fn reset() {
    let mut state = manager().lock().await;
    if let Some(client) = state.client.take() {
        client.shutdown();
    }
    state.refusal = None;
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

async fn open_catalog(credentials: Credentials, persist: bool) -> Result<Client, OpenError> {
    Ok(Client::new(open_session(credentials, persist).await?))
}

async fn open_session(credentials: Credentials, persist: bool) -> Result<Session, OpenError> {
    let native = Session::new(
        SessionConfig {
            proxy: login::proxy(),
            ..Default::default()
        },
        Some(login::cache()?),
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

pub(crate) fn description() -> &'static str {
    match manager().try_lock() {
        Err(_) => "connecting",
        Ok(state) => match state.ready() {
            None => "not_connected",
            Some(_) => "signed_in",
        },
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
