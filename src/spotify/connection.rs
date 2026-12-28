//! Own the daemon's metadata connection and reconnect policy. Audio is Soloist's.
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
/// Let this process use the saved login. Only the daemon does.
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
    state.publish(open_cached().await)
}
pub async fn log_in(credentials: Credentials) -> Result<(), Unavailable> {
    let mut state = manager().lock().await;
    let ok = state
        .publish(open_catalog(credentials).await.map(Some))
        .map(|_| ());
    // Drop the temporary session immediately so CLI login / first-launch does
    // not keep a live librespot connection open alongside the daemon.
    state.client = None;
    ok
}
async fn open_cached() -> Result<Option<Client>, OpenError> {
    if let Some(credentials) = login::cache()?.credentials() {
        let paired = super::auth::paired_username().await?;
        if paired
            .as_deref()
            .is_some_and(|user| credentials.username.as_deref() != Some(user))
        {
            return Err(OpenError::Other(anyhow::anyhow!(
                "The catalog and Soloist belong to different Spotify accounts"
            )));
        }
        return open_catalog(credentials).await.map(Some);
    }
    Ok(super::auth::SoloistAuth::load().await?.map(Client::paired))
}
async fn open_catalog(credentials: Credentials) -> Result<Client, OpenError> {
    Ok(Client::new(open_session(credentials).await?))
}
async fn open_session(credentials: Credentials) -> Result<Session, OpenError> {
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
        native.connect(credentials, true).await?;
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
/// Only a saved credential for the paired account may serve a restricted request.
pub(super) async fn catalog_fallback(username: &str) -> Result<Option<Session>> {
    let credential = login::cache()?
        .credentials()
        .filter(|credential| credential.username.as_deref() == Some(username));
    match credential {
        Some(credential) => open_session(credential)
            .await
            .map(Some)
            .map_err(|error| match error {
                OpenError::NotPremium => anyhow::anyhow!("Spotify Premium is required"),
                OpenError::Other(error) => error,
            }),
        None => Ok(None),
    }
}
pub(crate) async fn catalog_for_pairing() -> Result<Session> {
    let mut state = manager().lock().await;
    if let Some(session) = state.ready().and_then(|client| client.catalog_session()) {
        return Ok(session);
    }
    let credential = login::cache()?
        .credentials()
        .context("Spotify is not signed in; run rspc login")?;
    let client = state.publish(open_catalog(credential).await.map(Some))?;
    client
        .catalog_session()
        .context("Spotify cannot be reached")
}
pub(crate) async fn maintain() -> Result<()> {
    if let Ok(client) = current().await {
        client.prepare().await?;
    }
    Ok(())
}
pub(crate) fn description() -> &'static str {
    match manager().try_lock() {
        Err(_) => "connecting",
        Ok(state) => match state.ready() {
            None => "not_connected",
            Some(client) if client.is_paired() => "soloist",
            Some(_) => "catalog",
        },
    }
}
/// Soloist already confirmed playback. Check identity locally without
/// depending on the library, profiles or a live catalog connection.
pub(crate) async fn check_pairing() -> Result<()> {
    let paired = super::auth::paired_username().await?;
    let credentials = login::cache()?.credentials();
    check_accounts(paired.as_deref(), credentials.as_ref())?;
    manager().lock().await.refusal = None;
    Ok(())
}

fn check_accounts(paired: Option<&str>, catalog: Option<&Credentials>) -> Result<()> {
    let user = paired
        .filter(|user| !user.is_empty())
        .context("Soloist has not saved its login yet")?;
    anyhow::ensure!(
        catalog.is_none_or(|credentials| credentials.username.as_deref() == Some(user)),
        "Soloist and the catalog need a matching Spotify login"
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_needs_no_catalog_but_rejects_a_different_account() {
        assert!(check_accounts(Some("listener"), None).is_ok());
        assert!(check_accounts(None, None).is_err());
        let mut cached = Credentials::with_access_token("fixture");
        assert!(check_accounts(Some("listener"), Some(&cached)).is_err());
        cached.username = Some("listener".into());
        assert!(check_accounts(Some("listener"), Some(&cached)).is_ok());
        assert!(check_accounts(Some("other"), Some(&cached)).is_err());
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
