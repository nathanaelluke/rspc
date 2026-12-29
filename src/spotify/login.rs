//! Catalog authorization through oauth2 and a private librespot credential cache.
use anyhow::Result;
use librespot_core::{authentication::Credentials, cache::Cache};
use oauth2::{
    AuthType, ClientId, DeviceAuthorizationUrl, EndpointNotSet, EndpointSet, Scope,
    StandardDeviceAuthorizationResponse, TokenResponse, TokenUrl, basic::BasicClient,
};
use std::{path::PathBuf, time::Duration};

type OAuth = BasicClient<EndpointNotSet, EndpointSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

const CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";

fn folder() -> PathBuf {
    crate::paths::cache().join("streaming_cache")
}
/// Where librespot keeps its login, and songs up to this size.
pub fn cache(audio_mb: u32) -> Result<Cache> {
    let folder = folder();
    crate::paths::create_folder(&folder)?;
    let audio = folder.join("audio");
    let limit = u64::from(audio_mb) * 1024 * 1024;
    let audio = (audio_mb > 0).then_some(audio);
    Ok(Cache::new(Some(folder), None, audio, Some(limit))?)
}
pub fn credentials() -> Option<Credentials> {
    let exists = folder().join("credentials.json").is_file();
    exists.then(|| cache(0).ok()?.credentials()).flatten()
}
pub fn forget() -> Result<()> {
    match std::fs::remove_file(folder().join("credentials.json")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
pub fn proxy() -> Option<url::Url> {
    [
        "RSPC_STREAMING_PROXY",
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
    ]
    .iter()
    .filter_map(|name| url::Url::parse(&std::env::var(name).ok()?).ok())
    .find(|url| url.scheme() == "http")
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
    let oauth = BasicClient::new(ClientId::new(CLIENT_ID.into()))
        .set_auth_type(AuthType::RequestBody)
        .set_device_authorization_url(DeviceAuthorizationUrl::new(
            "https://accounts.spotify.com/oauth2/device/authorize".into(),
        )?)
        .set_token_uri(TokenUrl::new(
            "https://accounts.spotify.com/api/token".into(),
        )?);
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
