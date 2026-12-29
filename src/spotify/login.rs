//! Catalog authorization through oauth2 and a private librespot credential cache.
use anyhow::Result;
use librespot_core::{authentication::Credentials, cache::Cache};
use oauth2::{
    AuthType, ClientId, DeviceAuthorizationUrl, EndpointNotSet, EndpointSet, Scope,
    StandardDeviceAuthorizationResponse, TokenResponse, TokenUrl, basic::BasicClient,
};
use std::{path::PathBuf, time::Duration};

type OAuth = BasicClient<EndpointNotSet, EndpointSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

pub fn cache_path() -> PathBuf {
    crate::paths::cache().join("streaming_cache")
}
pub fn cache() -> Result<Cache> {
    cache_with_audio_limit(None)
}
pub fn cache_with_audio_limit(audio_limit_mb: Option<u32>) -> Result<Cache> {
    let path = cache_path();
    crate::paths::ensure_private_dir(&path)?;
    let (audio_dir, limit) = match audio_limit_mb {
        Some(0) | None => (None, None),
        Some(mb) => {
            let dir = path.join("audio");
            crate::paths::ensure_private_dir(&dir)?;
            (Some(dir), Some(u64::from(mb) * 1024 * 1024))
        }
    };
    Ok(Cache::new(Some(path), None, audio_dir, limit)?)
}
pub fn available() -> Result<bool> {
    if !cache_path().join("credentials.json").is_file() {
        return Ok(false);
    }
    Ok(cache()?.credentials().is_some())
}
pub(crate) fn cached_account() -> Option<String> {
    cache_path()
        .join("credentials.json")
        .is_file()
        .then(|| cache().ok()?.credentials()?.username)
        .flatten()
}
pub fn forget() -> Result<()> {
    match std::fs::remove_file(cache_path().join("credentials.json")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
pub fn proxy() -> Option<url::Url> {
    for key in [
        "RSPC_STREAMING_PROXY",
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
    ] {
        let Some(url) = std::env::var(key)
            .ok()
            .and_then(|value| url::Url::parse(&value).ok())
            .filter(|url| url.scheme() == "http")
        else {
            continue;
        };
        return Some(url);
    }
    None
}
pub struct DeviceLogin {
    http: reqwest::Client,
    oauth: OAuth,
    device: StandardDeviceAuthorizationResponse,
}
impl DeviceLogin {
    /// The approval page, with the code already filled in when Spotify offers it.
    pub fn url(&self) -> &str {
        self.device
            .verification_uri_complete()
            .map(|url| url.secret().as_str())
            .filter(|url| url.starts_with("https://"))
            .unwrap_or(self.device.verification_uri().as_str())
    }
    pub fn code(&self) -> &str {
        self.device.user_code().secret()
    }
    pub async fn finish(self) -> Result<Credentials> {
        let authorized = self
            .oauth
            .exchange_device_access_token(&self.device)
            .request_async(&self.http, tokio::time::sleep, None)
            .await?;
        Ok(Credentials::with_access_token(
            authorized.access_token().secret(),
        ))
    }
}
pub async fn begin_login() -> Result<DeviceLogin> {
    let oauth = BasicClient::new(ClientId::new(super::endpoints::DESKTOP_CLIENT_ID.into()))
        .set_auth_type(AuthType::RequestBody)
        .set_device_authorization_url(DeviceAuthorizationUrl::new(
            super::endpoints::DEVICE_AUTH_URL.into(),
        )?)
        .set_token_uri(TokenUrl::new(super::endpoints::TOKEN_URL.into())?);
    let mut http_builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(proxy_url) = proxy()
        && let Ok(p) = reqwest::Proxy::all(proxy_url.as_str())
    {
        http_builder = http_builder.proxy(p);
    }
    let http = http_builder.build()?;
    let scopes = [
        "streaming",
        "user-library-read",
        "user-read-private",
        "user-read-currently-playing",
        "user-read-playback-state",
        "user-modify-playback-state",
    ]
    .map(|name| Scope::new(name.into()));
    let device = oauth
        .exchange_device_code()
        .add_scopes(scopes)
        .request_async(&http)
        .await?;
    Ok(DeviceLogin {
        http,
        oauth,
        device,
    })
}
