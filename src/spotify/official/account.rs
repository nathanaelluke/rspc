//! The user's approval of their own app, and the access tokens it gives.
use super::{Api, announce, clear_notice};
use anyhow::{Context, Result, bail};
use oauth2::{
    AuthType, ClientId, EndpointNotSet, EndpointSet, RefreshToken, RequestTokenError,
    TokenResponse, TokenUrl, basic::BasicClient, basic::BasicErrorResponseType,
    basic::BasicTokenResponse,
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::OwnedMutexGuard;

pub(super) const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const ENDED: &str = "The approval of your Spotify app has ended; run rspc login --official";
/// Renew a token this many seconds before it ends.
const MARGIN: i64 = 60;

pub(super) type OAuth =
    BasicClient<EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;
pub(super) fn oauth(client_id: &str, token_url: &str) -> Result<OAuth> {
    Ok(BasicClient::new(ClientId::new(client_id.into()))
        .set_auth_type(AuthType::RequestBody)
        .set_token_uri(TokenUrl::new(token_url.into())?))
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Approval {
    pub client_id: String,
    /// The Spotify user who approved the app.
    pub user: String,
    /// Empty once the approval has ended.
    refresh_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires: i64,
}
impl Approval {
    pub fn new(client_id: &str, user: &str, tokens: &BasicTokenResponse) -> Result<Self> {
        let mut approval = Self {
            client_id: client_id.into(),
            user: user.into(),
            ..Default::default()
        };
        approval.renew(tokens);
        anyhow::ensure!(
            !approval.refresh_token.is_empty(),
            "Spotify's answer has no refresh token"
        );
        Ok(approval)
    }
    fn renew(&mut self, tokens: &BasicTokenResponse) {
        self.access_token = tokens.access_token().secret().clone();
        let lifetime = tokens.expires_in().unwrap_or(Duration::from_secs(3600));
        self.expires = chrono::Utc::now().timestamp() + lifetime.as_secs().min(86_400) as i64;
        // The previous one stays valid when no new one is sent.
        if let Some(token) = tokens.refresh_token() {
            self.refresh_token = token.secret().clone();
        }
    }
    fn ended(&self) -> bool {
        self.refresh_token.is_empty()
    }
    pub fn load(file: &Path) -> Option<Self> {
        let bytes = std::fs::read(file).ok()?;
        serde_json::from_slice(&bytes)
            .map_err(|error| log::warn!("ignoring unreadable {}: {error}", file.display()))
            .ok()
    }
    pub fn save(&self, file: &Path) -> Result<()> {
        crate::paths::write_private_file_atomic(file, &serde_json::to_vec(self)?)
    }
}

fn modified(file: &Path) -> Option<SystemTime> {
    std::fs::metadata(file).ok()?.modified().ok()
}

/// The approval as last read. `rspc login` may replace the file at any time.
#[derive(Default)]
pub(super) struct Account {
    seen: Option<SystemTime>,
    approval: Option<Approval>,
    /// Whether the player uses the same account, and when that was checked.
    matches: Option<(Instant, bool)>,
}
impl Account {
    fn refresh(&mut self, file: &Path) {
        let modified = modified(file);
        if modified != self.seen {
            *self = Self {
                seen: modified,
                approval: modified.and_then(|_| Approval::load(file)),
                matches: None,
            };
            clear_notice();
            if self.approval.as_ref().is_some_and(Approval::ended) {
                announce(ENDED);
            }
        }
    }
    fn matches(&mut self) -> bool {
        let Some(approval) = &self.approval else {
            return false;
        };
        if let Some((at, matches)) = self.matches
            && at.elapsed() < Duration::from_secs(30)
        {
            return matches;
        }
        let matches = player().is_none_or(|user| user == approval.user);
        if !matches && self.matches.is_none_or(|(_, before)| before) {
            announce(
                "Your Spotify app was approved by another account than the player's; run rspc login --official",
            );
        }
        self.matches = Some((Instant::now(), matches));
        matches
    }
}

/// The account that the player and the unofficial connection use.
pub(super) fn player() -> Option<String> {
    #[cfg(test)]
    return None;
    #[cfg(not(test))]
    crate::spotify::login::cached_account()
}

impl Api {
    pub(super) async fn usable(&self) -> bool {
        let mut account = Arc::clone(&self.account).lock_owned().await;
        account.refresh(&self.file);
        if !account.matches() {
            return false;
        }
        if self.renew(account, None).await.is_ok() {
            return true;
        }
        // Without a connection the approval still counts; the request reports it.
        let account = self.account.lock().await;
        account.approval.as_ref().is_some_and(|it| !it.ended())
    }

    pub(super) async fn description(&self) -> &'static str {
        // Phone pairing polls diagnostics. It must not wait for a Web API refresh.
        let Ok(mut account) = self.account.try_lock() else {
            return "checking approval";
        };
        account.refresh(&self.file);
        let Some(approval) = &account.approval else {
            return "unofficial";
        };
        if approval.ended() {
            "unofficial (approval ended; run rspc login --official)"
        } else if account.matches() {
            "official"
        } else {
            "unofficial (approved by another account; run rspc login --official)"
        }
    }

    /// An access token other than the `refused` one.
    pub(super) async fn token(&self, refused: Option<&str>) -> Result<String> {
        let mut account = Arc::clone(&self.account).lock_owned().await;
        account.refresh(&self.file);
        self.renew(account, refused).await
    }

    async fn renew(
        &self,
        account: OwnedMutexGuard<Account>,
        refused: Option<&str>,
    ) -> Result<String> {
        let approval = account
            .approval
            .as_ref()
            .filter(|approval| !approval.ended())
            .context("Your Spotify app is not approved; run rspc login --official")?;
        if !approval.access_token.is_empty()
            && approval.expires > chrono::Utc::now().timestamp() + MARGIN
            && refused != Some(&approval.access_token)
        {
            return Ok(approval.access_token.clone());
        }
        // The answer brings the only refresh token that is still valid. It has to
        // be saved even if whoever asked for a song has given up by then.
        tokio::spawn(exchange(
            account,
            self.http.clone(),
            self.token_url.clone(),
            self.file.clone(),
        ))
        .await?
    }
}

async fn exchange(
    mut account: OwnedMutexGuard<Account>,
    http: reqwest::Client,
    token_url: String,
    file: PathBuf,
) -> Result<String> {
    let account = &mut *account;
    let approval = account.approval.as_mut().context(ENDED)?;
    let used = approval.refresh_token.clone();
    let answer = oauth(&approval.client_id, &token_url)?
        .exchange_refresh_token(&RefreshToken::new(used.clone()))
        .request_async(&http)
        .await;
    let news = match answer {
        Ok(tokens) => {
            approval.renew(&tokens);
            Ok(approval.access_token.clone())
        }
        Err(RequestTokenError::ServerResponse(error))
            if *error.error() == BasicErrorResponseType::InvalidGrant =>
        {
            // Approvals last six months, or until the user withdraws them.
            approval.refresh_token.clear();
            approval.access_token.clear();
            Err(ENDED)
        }
        Err(RequestTokenError::ServerResponse(error)) => {
            bail!("Spotify refused your app: {error}")
        }
        Err(_) => bail!("Spotify's sign-in could not be reached"),
    };
    // Keep a newer approval that `rspc login` has saved in the meantime.
    if Approval::load(&file).is_some_and(|saved| saved.refresh_token == used) {
        match approval.save(&file) {
            Ok(()) => account.seen = modified(&file),
            Err(error) => log::warn!("saving the approval of your Spotify app: {error:#}"),
        }
    }
    news.map_err(|message| {
        announce(message);
        anyhow::Error::msg(message)
    })
}
